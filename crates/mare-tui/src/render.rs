//! Node → lines layout. Called every frame for cached nodes; cheap — the expensive layouts
//! (Markdown, wrapping a long paragraph, a tool-output preview cut from a long output) are cached
//! by content in bounded LRUs.

use super::style::*;
use super::{diff, frame, highlight, markdown};
use mare_shared::ui::Node;

// Keep in sync with the Lua-node limit in mare-binding/src/ui_node.rs.
const MAX_GAP_LINES: usize = 1_000;

/// The animation frame that means "no motion": spinners draw
/// a static marker instead of cycling.
pub const STATIC_FRAME: usize = usize::MAX;

/// The animation frame that means "pick frame by wall-clock [`anim_millis`]" (live TUI),
/// so `Node::Spinner` cannot be starved by `ui_rx` traffic while snapshot callers passing
/// explicit indices (`0..`) stay deterministic.
pub const WALL_CLOCK_FRAME: usize = usize::MAX - 1;

const SPINNER_STEP_MS: u64 = 80;

pub use mare_shared::time::{anim_millis, clock_now, set_clock};

/// The spinner glyph for an animation frame: the theme's frames (`mare.o.spinner`), or its
/// still marker for [`STATIC_FRAME`]. Under [`WALL_CLOCK_FRAME`] the frame index is derived
/// from [`anim_millis`] (matching [`Node::Frames`]). Data read from the theme; no Lua on the frame path.
pub fn spinner_glyph(theme: &Theme, frame: usize) -> &str {
    if frame == STATIC_FRAME {
        theme.spinner_glyph(0, true)
    } else if frame == WALL_CLOCK_FRAME {
        theme.spinner_glyph((anim_millis() / SPINNER_STEP_MS) as usize, false)
    } else {
        theme.spinner_glyph(frame, false)
    }
}

pub fn render_node(node: &Node, width: usize, theme: &Theme, frame: usize) -> Vec<Line> {
    render_node_with_expand_key(node, width, theme, frame, Some("ctrl+o"))
}

pub fn render_node_with_expand_key(
    node: &Node,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
) -> Vec<Line> {
    render_inner(node, width, theme, frame, expand_key, RenderCtx::root(None))
}

/// Like [`render_node_with_expand_key`], binding a stable transcript `block_id` so rebuilt
/// presentations for the same block keep identical OSC 8 document link IDs across redraws.
pub fn render_node_for_block(
    node: &Node,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
    block_id: u64,
) -> Vec<Line> {
    render_node_for_block_tr(node, width, theme, frame, expand_key, block_id, None)
}

/// Like [`render_node_for_block`], translating clip and omission hints via `tx` when present.
pub fn render_node_for_block_tr(
    node: &Node,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
    block_id: u64,
    tx: Option<mare_shared::i18n::Bound<'_>>,
) -> Vec<Line> {
    render_inner(node, width, theme, frame, expand_key, RenderCtx::root_tr(Some(block_id), tx))
}

const TAG_LINES: u8 = 1;
const TAG_ROW: u8 = 2;
const TAG_SPLIT: u8 = 3;
const TAG_DIFF_FOLD: u8 = 4;

#[derive(Copy, Clone)]
struct RenderCtx<'a> {
    block_id: Option<u64>,
    path_hash: u64,
    tx: Option<mare_shared::i18n::Bound<'a>>,
}

impl<'a> RenderCtx<'a> {
    const fn root(block_id: Option<u64>) -> Self {
        Self { block_id, path_hash: 0, tx: None }
    }

    const fn root_tr(block_id: Option<u64>, tx: Option<mare_shared::i18n::Bound<'a>>) -> Self {
        Self { block_id, path_hash: 0, tx }
    }

    fn child(self, tag: u8, index: usize) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        (self.path_hash, tag, index).hash(&mut h);
        Self { block_id: self.block_id, path_hash: h.finish(), tx: self.tx }
    }

    fn doc_id(self, node_doc_id: u32) -> u32 {
        if let Some(bid) = self.block_id {
            markdown::doc_id_for_block(bid, self.path_hash)
        } else if node_doc_id != 0 {
            if self.path_hash == 0 {
                node_doc_id
            } else {
                markdown::doc_id_for_block(u64::from(node_doc_id), self.path_hash)
            }
        } else {
            next_md_doc_id()
        }
    }
}

fn unwrap_shared(mut node: &Node) -> &Node {
    while let Node::Shared(inner) = node {
        node = inner;
    }
    node
}

fn is_diff_node(node: &Node) -> bool {
    matches!(unwrap_shared(node), Node::Diff { .. } | Node::Unified { .. })
}

fn clip_hints(
    clipped: usize,
    omitted: usize,
    expand_key: Option<&str>,
    theme: &Theme,
    width: usize,
    tx: Option<mare_shared::i18n::Bound<'_>>,
) -> Vec<Line> {
    let ellipsis = if theme.icons == "ascii" { "..." } else { "…" };
    let key = expand_key.filter(|k| !k.is_empty());
    let mut hints = Vec::with_capacity(2);
    if clipped > 0 {
        let count_s = clipped.to_string();
        let text = match (tx, clipped == 1, key) {
            (Some(t), true, Some(k)) => t.trf(
                "{ellipsis} {count} more line ({key} to expand)",
                &[("ellipsis", ellipsis), ("count", &count_s), ("key", k)],
            ),
            (Some(t), false, Some(k)) => t.trf(
                "{ellipsis} {count} more lines ({key} to expand)",
                &[("ellipsis", ellipsis), ("count", &count_s), ("key", k)],
            ),
            (Some(t), true, None) => {
                t.trf("{ellipsis} {count} more line", &[("ellipsis", ellipsis), ("count", &count_s)])
            }
            (Some(t), false, None) => {
                t.trf("{ellipsis} {count} more lines", &[("ellipsis", ellipsis), ("count", &count_s)])
            }
            (None, singular, k) => {
                let suffix = k.map(|k| format!(" ({k} to expand)")).unwrap_or_default();
                format!("{ellipsis} {clipped} more line{}{suffix}", if singular { "" } else { "s" })
            }
        };
        let line = Line::styled(text, theme.fg("dim"));
        hints.push(truncate_line(&line, width));
    }
    if omitted > 0 {
        let count_s = omitted.to_string();
        let text = match (tx, omitted == 1, key) {
            (Some(t), true, Some(k)) => t.trf(
                "{ellipsis} {count} output line omitted ({key} for details)",
                &[("ellipsis", ellipsis), ("count", &count_s), ("key", k)],
            ),
            (Some(t), false, Some(k)) => t.trf(
                "{ellipsis} {count} output lines omitted ({key} for details)",
                &[("ellipsis", ellipsis), ("count", &count_s), ("key", k)],
            ),
            (Some(t), true, None) => {
                t.trf("{ellipsis} {count} output line omitted", &[("ellipsis", ellipsis), ("count", &count_s)])
            }
            (Some(t), false, None) => {
                t.trf("{ellipsis} {count} output lines omitted", &[("ellipsis", ellipsis), ("count", &count_s)])
            }
            (None, singular, k) => {
                let suffix = k.map(|k| format!(" ({k} for details)")).unwrap_or_default();
                format!("{ellipsis} {omitted} output line{} omitted{suffix}", if singular { "" } else { "s" })
            }
        };
        let line = Line::styled(text, theme.fg("dim"));
        hints.push(truncate_line(&line, width));
    }
    hints
}

fn render_tail_groups(
    node: &Node,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
    ctx: RenderCtx,
) -> Vec<Vec<Line>> {
    let width = width.max(4);
    match unwrap_shared(node) {
        Node::Empty => vec![],
        Node::Line(l) => vec![vec![truncate_line(&l.resolve(theme), width)]],
        Node::Paragraph { line, indent, hard_wrap } => {
            let resolved = line.resolve(theme);
            let indent_spans: Vec<Span> = indent.iter().map(|s| s.resolve(theme)).collect();
            let parts = split_line(&resolved);
            if parts.len() <= 1 && resolved.width() <= width {
                return vec![vec![resolved]];
            }
            parts
                .into_iter()
                .map(|part| {
                    if *hard_wrap {
                        mare_shared::style::wrap_line_indent_hard(&part, width, &indent_spans)
                    } else {
                        wrap_line_indent(&part, width, &indent_spans)
                    }
                })
                .collect()
        }
        Node::Lines(items) => items
            .iter()
            .enumerate()
            .flat_map(|(i, item)| render_tail_groups(item, width, theme, frame, expand_key, ctx.child(TAG_LINES, i)))
            .collect(),
        Node::Indent { first, rest, child } => {
            let first_sp: Vec<Span> = first.iter().map(|s| s.resolve(theme)).collect();
            let rest_sp: Vec<Span> = rest.iter().map(|s| s.resolve(theme)).collect();
            let fw: usize = first_sp.iter().map(Span::width).sum();
            let rw: usize = rest_sp.iter().map(Span::width).sum();
            let inner =
                render_tail_groups(child, width.saturating_sub(fw.max(rw)).max(4), theme, frame, expand_key, ctx);
            let mut is_first_line = true;
            inner
                .into_iter()
                .map(|group| {
                    group
                        .into_iter()
                        .map(|l| {
                            let fill = l.fill_bg;
                            let pfx = if is_first_line {
                                is_first_line = false;
                                first_sp.clone()
                            } else {
                                rest_sp.clone()
                            };
                            let mut nl = l.prefixed(pfx);
                            nl.fill_bg = fill;
                            nl
                        })
                        .collect()
                })
                .collect()
        }
        other => render_inner(other, width, theme, frame, expand_key, ctx).into_iter().map(|l| vec![l]).collect(),
    }
}

fn render_diff_fold_lines(
    items: &[Node],
    budget: usize,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
    ctx: RenderCtx,
) -> Vec<Line> {
    let rendered: Vec<Vec<Line>> = items
        .iter()
        .enumerate()
        .map(|(i, c)| render_inner(c, width, theme, frame, expand_key, ctx.child(TAG_DIFF_FOLD, i)))
        .collect();
    let mut remaining = budget;
    let mut diffs_left = items.iter().filter(|c| is_diff_node(c)).count();
    let mut omitted_diff_lines = 0usize;
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let is_header_before_diff = !is_diff_node(item) && i + 1 < items.len() && is_diff_node(&items[i + 1]);
        if is_header_before_diff {
            if remaining > 0 {
                out.extend(rendered[i].iter().cloned());
            } else {
                omitted_diff_lines += rendered[i].len();
            }
            continue;
        }
        if is_diff_node(item) {
            diffs_left -= 1;
            if remaining == 0 {
                omitted_diff_lines += rendered[i].len();
            } else {
                let allow = if remaining > diffs_left { remaining - diffs_left } else { 1 };
                let lines = &rendered[i];
                let used = lines.len().min(allow);
                remaining = remaining.saturating_sub(used);
                let clipped = lines.len().saturating_sub(allow);
                out.extend(lines.iter().take(allow).cloned());
                if clipped > 0 {
                    out.extend(clip_hints(clipped, 0, expand_key, theme, width, ctx.tx));
                }
            }
            continue;
        }
        if omitted_diff_lines > 0 {
            out.extend(clip_hints(omitted_diff_lines, 0, expand_key, theme, width, ctx.tx));
            omitted_diff_lines = 0;
        }
        out.extend(rendered[i].iter().cloned());
    }
    if omitted_diff_lines > 0 {
        out.extend(clip_hints(omitted_diff_lines, 0, expand_key, theme, width, ctx.tx));
    }
    out
}

fn render_inner(
    node: &Node,
    width: usize,
    theme: &Theme,
    frame: usize,
    expand_key: Option<&str>,
    ctx: RenderCtx,
) -> Vec<Line> {
    let width = width.max(4);
    match node {
        Node::Empty => vec![],
        Node::Shared(child) => render_inner(child, width, theme, frame, expand_key, ctx),
        Node::Line(l) => vec![truncate_line(&l.resolve(theme), width)],
        Node::Paragraph { line, indent, hard_wrap } => {
            let wrap = || {
                let line = line.resolve(theme);
                let indent: Vec<Span> = indent.iter().map(|s| s.resolve(theme)).collect();
                let mut out = vec![];
                // honor embedded newlines
                for part in split_line(&line) {
                    if *hard_wrap {
                        out.extend(mare_shared::style::wrap_line_indent_hard(&part, width, &indent));
                    } else {
                        out.extend(wrap_line_indent(&part, width, &indent));
                    }
                }
                out
            };
            // a paragraph that fits needs no work; one that wraps is cached by (content, width, theme_gen)
            if line.width() <= width && !line.spans.iter().any(|s| s.text.contains('\n')) {
                return vec![line.resolve(theme)];
            }
            cache::WRAP.get_or_insert(cache::key(&(line, indent, hard_wrap), width), wrap)
        }
        Node::Lines(items) => {
            let mut lines = vec![];
            for (i, item) in items.iter().enumerate() {
                let _offset = super::image::row_offset(lines.len());
                lines.extend(render_inner(item, width, theme, frame, expand_key, ctx.child(TAG_LINES, i)));
            }
            lines
        }
        Node::Markdown { text, doc_id } => {
            let eff_doc_id = ctx.doc_id(*doc_id);
            if mare_shared::markdown::has_images(text) {
                markdown::render_markdown_with_doc_id(text, width, theme, eff_doc_id)
            } else {
                cache::MARKDOWN.get_or_insert(
                    cache::key(&(text, eff_doc_id, super::image::generation(), theme.md.wrap_code), width),
                    || markdown::render_markdown_with_doc_id(text, width, theme, eff_doc_id),
                )
            }
        }
        Node::PresentedMarkdown { text, blocks, doc_id } => {
            let eff_doc_id = ctx.doc_id(*doc_id);
            markdown::render_presented_with_doc_id(text, width, theme, blocks, frame, eff_doc_id)
        }
        Node::Code { code, lang } => cache::CODE_DIFF
            .get_or_insert(cache::code_diff_key(0, &(code, lang), width, theme), || {
                highlight::highlight(code, lang, theme).into_iter().flat_map(|l| wrap_line(&l, width)).collect()
            }),
        Node::Diff { old, new, path } => cache::CODE_DIFF
            .get_or_insert(cache::code_diff_key(1, &(old, new, path.as_deref()), width, theme), || {
                diff::render_diff(old, new, path.as_deref(), width, theme)
            }),
        Node::Unified { diff, path, lines } => cache::CODE_DIFF
            .get_or_insert(cache::code_diff_key(2, &(diff, path.as_deref(), lines), width, theme), || {
                diff::render_unified(diff, path.as_deref(), *lines, width, theme)
            }),
        Node::Indent { first, rest, child } => {
            let first: Vec<Span> = first.iter().map(|s| s.resolve(theme)).collect();
            let rest: Vec<Span> = rest.iter().map(|s| s.resolve(theme)).collect();
            let fw: usize = first.iter().map(Span::width).sum();
            let rw: usize = rest.iter().map(Span::width).sum();
            let inner = render_inner(child, width.saturating_sub(fw.max(rw)).max(4), theme, frame, expand_key, ctx);
            inner
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let fill = l.fill_bg;
                    let mut nl = l.prefixed(if i == 0 { first.clone() } else { rest.clone() });
                    nl.fill_bg = fill;
                    nl
                })
                .collect()
        }
        Node::Gap(n) => vec![Line::empty(); (*n).min(MAX_GAP_LINES)],
        Node::Image { image_id, resource, fallback, path, bytes, max_rows, max_cols } => {
            let src = match (resource, path, bytes) {
                (Some(resource), _, _) => super::image::Source::Resource(resource.clone()),
                (_, _, Some(b)) => super::image::Source::Bytes(b.clone()),
                (_, Some(p), None) => super::image::Source::Path(p.clone()),
                (None, None, None) => return vec![],
            };
            if let Some(fallback) = fallback
                && (super::image::protocol() == super::image::Protocol::None
                    || matches!(&src,super::image::Source::Resource(r) if r.resolver.closed())
                    || super::image::failed(&src, *max_cols, *max_rows, width))
            {
                return render_inner(fallback, width, theme, frame, expand_key, ctx);
            }
            super::image::render_with_label(
                &src,
                *max_rows,
                (*max_cols).min(width),
                width,
                theme,
                *image_id,
                path.as_deref(),
            )
        }
        Node::Frames { frames, ms, still } => {
            let pick = if frame == STATIC_FRAME || frames.is_empty() {
                still.as_ref()
            } else {
                &frames[(anim_millis() / (*ms).max(1)) as usize % frames.len()]
            };
            render_inner(pick, width, theme, frame, expand_key, ctx)
        }
        Node::Row(items) => {
            let mut l = Line::new(vec![]);
            for (i, n) in items.iter().enumerate() {
                if let Some(first) =
                    render_inner(n, width, theme, frame, expand_key, ctx.child(TAG_ROW, i)).into_iter().next()
                {
                    l.priority = l.priority.max(first.priority);
                    l.spans.extend(first.spans);
                }
            }
            vec![truncate_line(&l, width)]
        }
        Node::Spinner(label) => {
            let g = spinner_glyph(theme, frame);
            let mut l = Line::new(vec![Span::styled(format!("{g} "), theme.fg("accent"))]);
            l.spans.extend(label.spans.iter().map(|s| s.resolve(theme)));
            vec![truncate_line(&l, width)]
        }
        Node::Elapsed { base_ms, sampled_anim_ms, running, style } => {
            let elapsed_ms = if !*running || frame == STATIC_FRAME {
                *base_ms
            } else if frame == WALL_CLOCK_FRAME {
                base_ms.saturating_add(anim_millis().saturating_sub(*sampled_anim_ms))
            } else {
                base_ms.saturating_add((frame as u64).saturating_mul(1000))
            };
            let text = mare_shared::time::format_duration_ms(elapsed_ms);
            let l = Line::styled(text, style.resolve(theme));
            vec![truncate_line(&l, width)]
        }
        Node::Protect { priority, child } => render_inner(child, width, theme, frame, expand_key, ctx)
            .into_iter()
            .map(|mut l| {
                l.priority = l.priority.max(*priority);
                l
            })
            .collect(),
        Node::Block { title, footer, border_style, border, child } => {
            let set = frame::BorderSet::for_theme(border.as_deref().unwrap_or(&theme.border), &theme.icons);
            let mut o = frame::BoxOpts::new(set, theme.style(border_style));
            if theme.icons == "ascii" {
                o.scrollbar_char = "|";
            }
            o.title = title.iter().map(|s| s.resolve(theme)).collect();
            o.footer = footer.clone();
            o.scrollbar_style = theme.style("MareScrollbar");
            let inner = width.saturating_sub(4).max(1);
            let rows = match child.as_ref() {
                Node::List { items, selected, focused, height } => {
                    let resolved: Vec<Line> = items.iter().map(|l| l.resolve(theme)).collect();
                    let (rows, scroll) = frame::list_rows(&resolved, *selected, *focused, *height, inner, theme);
                    o.scroll = Some(scroll);
                    rows
                }
                c => {
                    let _offset = super::image::row_offset(1);
                    render_inner(c, inner, theme, frame, expand_key, ctx)
                }
            };
            frame::boxed(&rows, width, &o)
        }
        Node::List { items, selected, focused, height } => {
            let resolved: Vec<Line> = items.iter().map(|l| l.resolve(theme)).collect();
            frame::list_rows(&resolved, *selected, *focused, *height, width, theme).0
        }
        Node::Split { left, right, ratio, stack_below } => {
            let l_ctx = ctx.child(TAG_SPLIT, 0);
            let r_ctx = ctx.child(TAG_SPLIT, 1);
            if width < *stack_below {
                let mut out = render_inner(left, width, theme, frame, expand_key, l_ctx);
                let _offset = super::image::row_offset(out.len());
                out.extend(render_inner(right, width, theme, frame, expand_key, r_ctx));
                return out;
            }
            let lw = ((width as f32) * ratio.clamp(0.1, 0.9)) as usize;
            let rw = width.saturating_sub(lw + 1).max(4);
            frame::split(
                render_inner(left, lw, theme, frame, expand_key, l_ctx),
                render_inner(right, rw, theme, frame, expand_key, r_ctx),
                1,
            )
        }
        Node::Clip { max, tail, omitted, child } => {
            // a tool-output preview: the few rows cut from a possibly long output, cached by
            // content and structural position (an animated spinner inside can't be cached)
            let locale = ctx.tx.and_then(|t| t.locale());
            let key =
                cache::node_preview_key(node, width, expand_key, theme, ctx.block_id, ctx.path_hash, locale.as_deref());
            let clip = || {
                if *tail {
                    let groups = render_tail_groups(child, width, theme, frame, expand_key, ctx);
                    let total: usize = groups.iter().map(Vec::len).sum();
                    if total <= *max && *omitted == 0 {
                        return groups.into_iter().flatten().collect();
                    }
                    let mut kept_groups: Vec<Vec<Line>> = Vec::new();
                    let mut kept_rows = 0usize;
                    for g in groups.into_iter().rev() {
                        if kept_rows + g.len() <= *max {
                            kept_rows += g.len();
                            kept_groups.push(g);
                        } else if kept_groups.is_empty() {
                            let skip = g.len().saturating_sub(*max);
                            let partial: Vec<Line> = g.into_iter().skip(skip).collect();
                            kept_rows = partial.len();
                            kept_groups.push(partial);
                            break;
                        } else {
                            break;
                        }
                    }
                    let clipped = total.saturating_sub(kept_rows);
                    let mut hints = clip_hints(clipped, *omitted, expand_key, theme, width, ctx.tx);
                    for g in kept_groups.into_iter().rev() {
                        hints.extend(g);
                    }
                    return hints;
                }
                let lines = render_inner(child, width, theme, frame, expand_key, ctx);
                let clipped = lines.len().saturating_sub(*max);
                if clipped == 0 && *omitted == 0 {
                    return lines;
                }
                // These counts have different units: clipped screen rows are still available
                // on expansion, whereas omitted original output lines are no longer inline.
                let hints = clip_hints(clipped, *omitted, expand_key, theme, width, ctx.tx);
                let mut out = lines;
                out.truncate(*max);
                out.extend(hints);
                out
            };
            match key {
                Some(k) => cache::PREVIEW.get_or_insert(k, clip),
                None => clip(),
            }
        }
        Node::DiffFold { max, child } => {
            let locale = ctx.tx.and_then(|t| t.locale());
            let key =
                cache::node_preview_key(node, width, expand_key, theme, ctx.block_id, ctx.path_hash, locale.as_deref());
            let fold = || {
                if let Node::Lines(items) = unwrap_shared(child)
                    && items.len() > 1
                    && items.iter().any(is_diff_node)
                {
                    return render_diff_fold_lines(items, *max, width, theme, frame, expand_key, ctx);
                }
                let lines = render_inner(child, width, theme, frame, expand_key, ctx);
                let clipped = lines.len().saturating_sub(*max);
                if clipped == 0 {
                    return lines;
                }
                let mut out = lines;
                out.truncate(*max);
                out.extend(clip_hints(clipped, 0, expand_key, theme, width, ctx.tx));
                out
            };
            match key {
                Some(k) => cache::PREVIEW.get_or_insert(k, fold),
                None => fold(),
            }
        }
    }
}

/// Bounded render caches ( cache table's lesson: every cache has a cap, a full
/// cache evicts its least recently used entry — never everything at once). Keys hash the content,
/// the width and the layout generation ([`theme_gen`]: a theme, style, width-rule or `ambiwidth`
/// change), so a hit is exactly what rendering again would produce. A hit is copied out (callers
/// prefix and restyle the lines); the copy is far cheaper than parsing or wrapping again.
pub mod cache {
    use std::hash::{Hash, Hasher};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// The entries and their total line count.
    type Entries = Option<(lru::LruCache<u64, Vec<Line>>, usize)>;

    /// One bounded LRU: at most `cap` entries and `max_lines` rendered lines in all.
    pub struct Lru {
        name: &'static str,
        cap: AtomicUsize,
        max_lines: usize,
        inner: Mutex<Entries>,
    }

    /// Markdown nodes by content hash (tool results, notices, plugin panels; the streaming answer
    /// has its own block cache): 128 renders, 20,000 lines in all.
    pub static MARKDOWN: Lru = Lru::new("markdown", 128, 20_000);
    /// Wrapped paragraphs by (content, width): 1024 paragraphs, 20,000 lines.
    pub static WRAP: Lru = Lru::new("wrap", 1024, 20_000);
    /// Tool-output previews (the clipped compact view of a tool's output): 256 previews, 4,096
    /// lines.
    pub static PREVIEW: Lru = Lru::new("preview", 256, 4_096);
    /// Syntax-highlighted code blocks and rendered diffs (`Node::Code`, `Node::Diff`, `Node::Unified`).
    pub static CODE_DIFF: Lru = Lru::new("code_diff", 512, 40_000);

    impl Lru {
        const fn new(name: &'static str, cap: usize, max_lines: usize) -> Self {
            Self { name, cap: AtomicUsize::new(cap), max_lines, inner: Mutex::new(None) }
        }

        pub fn name(&self) -> &'static str {
            self.name
        }

        /// Entries cached now (tests, `/profile`).
        pub fn len(&self) -> usize {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |(c, _)| c.len())
        }

        /// Change the entry cap; 0 turns the cache off.
        pub fn set_capacity(&self, n: usize) {
            self.cap.store(n, Ordering::Relaxed);
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if n == 0 {
                *g = None;
            } else if let Some((c, lines)) = g.as_mut() {
                while c.len() > n {
                    if let Some((_, v)) = c.pop_lru() {
                        *lines -= v.len();
                    }
                }
                c.resize(std::num::NonZeroUsize::new(n).expect("n > 0"));
            }
        }

        pub fn get_or_insert(&self, key: u64, make: impl FnOnce() -> Vec<Line>) -> Vec<Line> {
            let cap = self.cap.load(Ordering::Relaxed);
            if cap == 0 || crate::image::layout_pass_active() {
                return make();
            }
            if let Some(hit) =
                self.inner.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|(c, _)| c.get(&key))
            {
                return hit.clone();
            }
            let waited = crate::image::unsettled();
            let v = make();
            // one render bigger than a quarter of the budget isn't kept (it would evict the rest);
            // nor one with a picture still being prepared (its placeholder would stick)
            if v.len() > self.max_lines / 4 || crate::image::unsettled() != waited {
                return v;
            }
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (c, lines) =
                g.get_or_insert_with(|| (lru::LruCache::new(std::num::NonZeroUsize::new(cap).expect("cap > 0")), 0));
            // at most `cap` entries (`push` hands back the replaced or evicted entry) and
            // `max_lines` lines
            *lines += v.len();
            if let Some((_, old)) = c.push(key, v.clone()) {
                *lines -= old.len();
            }
            while *lines > self.max_lines {
                match c.pop_lru() {
                    Some((_, old)) => *lines -= old.len(),
                    None => break,
                }
            }
            v
        }
    }

    fn hasher() -> rustc_hash::FxHasher {
        rustc_hash::FxHasher::default()
    }

    /// Key for hashable content at a width under the current layout generation.
    pub fn key<T: Hash + ?Sized>(content: &T, width: usize) -> u64 {
        let mut h = hasher();
        content.hash(&mut h);
        width.hash(&mut h);
        theme_gen().hash(&mut h);
        h.finish()
    }

    pub(super) fn code_diff_key<T: Hash>(tag: u8, content: &T, width: usize, theme: &Theme) -> u64 {
        let mut h = hasher();
        tag.hash(&mut h);
        content.hash(&mut h);
        width.hash(&mut h);
        theme_gen().hash(&mut h);
        (theme.color_mode as u8).hash(&mut h);
        (theme.icons == "ascii").hash(&mut h);
        theme.syntax.hash(&mut h);
        theme.styles.len().hash(&mut h);
        for name in [
            "MareCodeBlock",
            "md.code_block",
            "MareText",
            "MareDim",
            "MareMuted",
            "MareAccent",
            "MareDiffAddText",
            "MareDiffDeleteText",
            "MareDiffAdd",
            "MareDiffDelete",
            "MareDiffAddWord",
            "MareDiffDeleteWord",
        ] {
            theme.style(name).hash(&mut h);
        }
        h.finish()
    }

    /// Key for a node, or `None` when its output changes by itself (a spinner animates, an image
    /// registers its sequence with the write exit when drawn).
    #[cfg(test)]
    pub fn node_key(node: &Node, width: usize) -> Option<u64> {
        node_key_with_expand_key(node, width, Some("ctrl+o"))
    }

    pub fn node_key_with_expand_key(node: &Node, width: usize, expand_key: Option<&str>) -> Option<u64> {
        node_preview_key(node, width, expand_key, &Theme::default(), None, 0, None)
    }

    pub(super) fn node_preview_key(
        node: &Node,
        width: usize,
        expand_key: Option<&str>,
        theme: &Theme,
        block_id: Option<u64>,
        path_hash: u64,
        locale: Option<&str>,
    ) -> Option<u64> {
        let mut h = hasher();
        hash_node(node, &mut h)?;
        block_id.hash(&mut h);
        path_hash.hash(&mut h);
        width.hash(&mut h);
        theme_gen().hash(&mut h);
        crate::image::generation().hash(&mut h);
        expand_key.hash(&mut h);
        locale.hash(&mut h);
        (theme.icons == "ascii").hash(&mut h);
        theme.md.wrap_code.hash(&mut h);
        Some(h.finish())
    }

    fn hash_node(n: &Node, h: &mut rustc_hash::FxHasher) -> Option<()> {
        std::mem::discriminant(n).hash(h);
        match n {
            Node::Empty => {}
            Node::Shared(child) => hash_node(child, h)?,
            Node::Line(l) => l.hash(h),
            Node::Paragraph { line, indent, hard_wrap } => (line, indent, hard_wrap).hash(h),
            Node::Lines(items) => {
                items.len().hash(h);
                for i in items {
                    hash_node(i, h)?;
                }
            }
            Node::Markdown { text, doc_id } => (text, doc_id).hash(h),
            Node::PresentedMarkdown { .. } => return None,
            Node::Unified { diff, path, lines } => (diff, path, lines).hash(h),
            Node::Code { code, lang } => (code, lang).hash(h),
            Node::Diff { old, new, path } => (old, new, path).hash(h),
            Node::Indent { first, rest, child } => {
                (first, rest).hash(h);
                hash_node(child, h)?;
            }
            Node::Gap(k) => k.hash(h),
            Node::Image { .. } | Node::Spinner(_) | Node::Frames { .. } => return None,
            Node::Elapsed { base_ms, running, style, .. } => {
                if *running {
                    return None;
                }
                (base_ms, style).hash(h);
            }
            Node::Protect { priority, child } => {
                priority.hash(h);
                hash_node(child, h)?;
            }
            Node::Row(items) => {
                items.len().hash(h);
                for i in items {
                    hash_node(i, h)?;
                }
            }
            Node::Clip { max, tail, omitted, child } => {
                (max, tail, omitted).hash(h);
                hash_node(child, h)?;
            }
            Node::DiffFold { max, child } => {
                max.hash(h);
                hash_node(child, h)?;
            }
            Node::Block { title, footer, border_style, border, child } => {
                (title, footer, border_style, border).hash(h);
                hash_node(child, h)?;
            }
            Node::List { items, selected, focused, height } => (items, selected, focused, height).hash(h),
            Node::Split { left, right, ratio, stack_below } => {
                (ratio.to_bits(), stack_below).hash(h);
                hash_node(left, h)?;
                hash_node(right, h)?;
            }
        }
        Some(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn bounded_by_entries_and_lines_evicting_the_least_recently_used() {
            let c = Lru::new("t", 3, 10);
            let mk = |n: usize| move || vec![Line::raw("x"); n];
            for k in 0..3 {
                c.get_or_insert(k, mk(2));
            }
            assert_eq!(c.len(), 3);
            c.get_or_insert(0, || panic!("a hit doesn't render again"));
            c.get_or_insert(3, mk(2)); // over the entry cap: 1 (least recently used) goes
            assert_eq!(c.len(), 3);
            let mut rendered = false;
            c.get_or_insert(1, || {
                rendered = true;
                vec![]
            });
            assert!(rendered, "entry 1 was evicted, not 0");
            // over the line budget: old entries go until it fits
            c.get_or_insert(9, mk(2));
            c.get_or_insert(8, mk(2));
            let lines: usize = c.inner.lock().unwrap().as_ref().unwrap().0.iter().map(|(_, v)| v.len()).sum();
            assert!(lines <= 10);
            // too big to keep at all
            c.get_or_insert(7, mk(3));
            assert!(c.inner.lock().unwrap().as_ref().unwrap().0.peek(&7).is_none());
            c.set_capacity(0);
            assert_eq!(c.len(), 0);
        }

        #[test]
        fn a_theme_change_misses() {
            let a = key("same text", 40);
            assert_eq!(a, key("same text", 40));
            assert_ne!(a, key("same text", 41));
            theme_changed();
            assert_ne!(a, key("same text", 40));
            let spin = Node::Spinner(Line::raw("working"));
            assert!(node_key(&spin, 40).is_none());
            assert!(node_key(&Node::Clip { max: 2, tail: false, omitted: 0, child: Box::new(spin) }, 40).is_none());
        }
    }
}

/// Split a styled line at '\n' characters into several lines.
pub fn split_line(line: &Line) -> Vec<Line> {
    if !line.spans.iter().any(|s| s.text.contains('\n')) {
        return vec![line.clone()];
    }
    let mut out = vec![Line::blank_like(line)];
    for s in &line.spans {
        for (i, part) in s.text.split('\n').enumerate() {
            if i > 0 {
                out.push(Line::blank_like(line));
            }
            out.last_mut().unwrap().push(Span::styled(part, s.style));
        }
    }
    out
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
