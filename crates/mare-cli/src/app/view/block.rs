//! Transcript blocks: patching and (streaming) rendering.

use crate::app::*;

pub(in crate::app) struct Block {
    pub(super) id: u64,
    pub(in crate::app) kind: String,
    pub(super) node: Option<Node>,
    pub(super) has_anim: bool,
    pub(super) title: Option<String>,
    pub(super) md: Option<StreamingMarkdown>,
    pub(super) expanded: Option<Node>,
    pub(super) expanded_has_anim: bool,
    pub(in crate::app) finished: bool,
    /// for "Thought for N s" (thinking blocks)
    pub(super) started: Instant,
    pub(super) ended: Option<Instant>,
    /// lines already committed to scrollback while still streaming
    pub(in crate::app) partial: usize,
    /// streaming commit pacing + the committed source position
    pub(super) sc: mare_tui::stream::StreamCommit,
}

impl Block {
    pub(super) fn apply(&mut self, p: BlockPatch) {
        if let Some(k) = p.kind {
            self.kind = k;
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
            sm.set_text(&m);
            self.md = Some(sm);
        }
        if let Some(a) = p.append {
            self.md
                .get_or_insert_with(|| StreamingMarkdown::with_doc_id(mare_tui::markdown::doc_id_for_block(self.id, 0)))
                .push(&a);
        }
    }

    pub(in crate::app) fn stored_nodes(&self) -> Option<(Node, Node)> {
        Some((self.node.clone()?, self.expanded.clone()?))
    }

    /// The markdown source received so far (streaming answers), if this block has one.
    pub(in crate::app) fn source(&self) -> Option<&str> {
        self.md.as_ref().map(|md| md.text())
    }

    pub(super) fn effective_expanded(&self, expanded: bool, show_reasoning: bool) -> bool {
        expanded || (self.kind == "reasoning" && show_reasoning)
    }

    pub(super) fn has_images(&self, expanded: bool, show_reasoning: bool) -> bool {
        let expanded = self.effective_expanded(expanded, show_reasoning);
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
        expanded: bool,
        show_reasoning: bool,
        height: usize,
        expand_key: Option<&str>,
    ) -> Vec<Line> {
        if !self.has_images(expanded, show_reasoning) {
            return self.render(width, theme, frame, expanded, show_reasoning, expand_key);
        }
        let measured = {
            let _measure = mare_tui::image::measure_only();
            self.render(width, theme, frame, expanded, show_reasoning, expand_key)
        };
        let _window = mare_tui::image::window(measured.len().saturating_sub(height), measured.len());
        self.render(width, theme, frame, expanded, show_reasoning, expand_key)
    }

    pub(in crate::app) fn render(
        &mut self,
        width: usize,
        theme: &Theme,
        frame: usize,
        expanded: bool,
        show_reasoning: bool,
        expand_key: Option<&str>,
    ) -> Vec<Line> {
        // /show-reasoning: finished reasoning shows its expanded form instead of "Thought for N s"
        let expanded = self.effective_expanded(expanded, show_reasoning);
        if expanded && let Some(e) = &self.expanded {
            return mare_tui::render::render_node_for_block(e, width, theme, frame, expand_key, self.id);
        }
        if let Some(n) = &self.node {
            return mare_tui::render::render_node_for_block(n, width, theme, frame, expand_key, self.id);
        }
        let Some(md) = self.md.as_mut() else { return vec![] };
        match self.kind.as_str() {
            "reasoning" => {
                let style = theme.fg("MareReasoning");
                let show = expanded;
                // finished reasoning folds to one line; /show-reasoning or
                // the expanded view shows the text
                if self.finished && !show {
                    let secs = self.ended.unwrap_or_else(Instant::now).duration_since(self.started).as_secs().max(1);
                    let mut spans =
                        vec![Span::styled("◇ ", style), Span::styled(format!("Thought for {secs}s"), style)];
                    if let Some(key) = expand_key {
                        spans.push(Span::styled(format!("  ({key} to expand)"), theme.fg("dim")));
                    }
                    return vec![Line::new(spans)];
                }
                let inner = md.render(width.saturating_sub(2), theme);
                let mut lines: Vec<Line> = inner.into_iter().map(|l| l.base_style(style)).collect();
                if !show && lines.len() > 6 {
                    lines = lines.split_off(lines.len() - 6);
                }
                prefix_lines(lines, Span::styled("◇ ", style), Span::raw("  "))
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
        self.render(width, theme, frame, false, show_reasoning, None).into_iter().skip(skip).collect()
    }
    pub(super) fn has_animation(&self, expanded: bool, show_reasoning: bool) -> bool {
        if self.effective_expanded(expanded, show_reasoning) && self.expanded.is_some() {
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
            finished: true,
            started: Instant::now(),
            ended: Some(Instant::now()),
            partial: 0,
            sc: Default::default(),
        };
        assert!(!blk.has_images(false, false));
        assert!(blk.has_images(false, true), "show_reasoning must align has_images(false) with expanded render");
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
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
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
        let id_append = osc8_id(&blk.render(80, &theme, 0, false, false, None));

        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some("See [doc](https://example.com/doc)\nupdated".into()),
            append: None,
            expanded: None,
            kind: None,
        });
        let id_markdown = osc8_id(&blk.render(80, &theme, 0, false, false, None));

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
        let id_presented = osc8_id(&blk.render(80, &theme, 0, false, false, None));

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
        let id_other = osc8_id(&other.render(80, &theme, 0, false, false, None));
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
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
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
        let initial = blk.render(80, &theme, 0, false, false, None);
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
        let updated = blk.render(80, &theme, 0, false, false, None);
        let ansi = mare_shared::style::line_to_ansi(&updated[0], 80, mare_shared::style::ColorMode::TrueColor);
        assert!(
            ansi.contains(";https://example.com/doc\x1b\\") || ansi.contains(";https://example.com/doc\x07"),
            "full markdown replacement must resolve reference link instead of serving stale prefix cache: {ansi:?}"
        );
    }
}
