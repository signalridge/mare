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
    render_inner(node, width, theme, frame, expand_key, RenderCtx::root(Some(block_id)))
}

const TAG_LINES: u8 = 1;
const TAG_ROW: u8 = 2;
const TAG_SPLIT: u8 = 3;
const TAG_DIFF_FOLD: u8 = 4;

#[derive(Copy, Clone)]
struct RenderCtx {
    block_id: Option<u64>,
    path_hash: u64,
}

impl RenderCtx {
    const fn root(block_id: Option<u64>) -> Self {
        Self { block_id, path_hash: 0 }
    }

    fn child(self, tag: u8, index: usize) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        (self.path_hash, tag, index).hash(&mut h);
        Self { block_id: self.block_id, path_hash: h.finish() }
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

fn clip_hints(clipped: usize, omitted: usize, expand_key: Option<&str>, theme: &Theme, width: usize) -> Vec<Line> {
    let ellipsis = if theme.icons == "ascii" { "..." } else { "…" };
    let key = expand_key.filter(|k| !k.is_empty());
    let mut hints = Vec::with_capacity(2);
    if clipped > 0 {
        let suffix = key.map(|k| format!(" ({k} to expand)")).unwrap_or_default();
        let line = Line::styled(
            format!("{ellipsis} {clipped} more line{}{suffix}", if clipped == 1 { "" } else { "s" }),
            theme.fg("dim"),
        );
        hints.push(truncate_line(&line, width));
    }
    if omitted > 0 {
        let suffix = key.map(|k| format!(" ({k} for details)")).unwrap_or_default();
        let line = Line::styled(
            format!("{ellipsis} {omitted} output line{} omitted{suffix}", if omitted == 1 { "" } else { "s" }),
            theme.fg("dim"),
        );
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
                    out.extend(clip_hints(clipped, 0, expand_key, theme, width));
                }
            }
            continue;
        }
        if omitted_diff_lines > 0 {
            out.extend(clip_hints(omitted_diff_lines, 0, expand_key, theme, width));
            omitted_diff_lines = 0;
        }
        out.extend(rendered[i].iter().cloned());
    }
    if omitted_diff_lines > 0 {
        out.extend(clip_hints(omitted_diff_lines, 0, expand_key, theme, width));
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
                cache::MARKDOWN
                    .get_or_insert(cache::key(&(text, eff_doc_id, super::image::generation()), width), || {
                        markdown::render_markdown_with_doc_id(text, width, theme, eff_doc_id)
                    })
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
            let key = cache::node_preview_key(node, width, expand_key, &theme.icons, ctx.block_id, ctx.path_hash);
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
                    let mut hints = clip_hints(clipped, *omitted, expand_key, theme, width);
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
                let hints = clip_hints(clipped, *omitted, expand_key, theme, width);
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
            let key = cache::node_preview_key(node, width, expand_key, &theme.icons, ctx.block_id, ctx.path_hash);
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
                out.extend(clip_hints(clipped, 0, expand_key, theme, width));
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
    /// has its own block cache): 128 renders, 20,000 lines in all. `perf.markdown_cache`.
    pub static MARKDOWN: Lru = Lru::new("markdown", 128, 20_000);
    /// Wrapped paragraphs by (content, width): 1024 paragraphs, 20,000 lines. `perf.wrap_cache`.
    pub static WRAP: Lru = Lru::new("wrap", 1024, 20_000);
    /// Tool-output previews (the clipped compact view of a tool's output): 256 previews, 4,096
    /// lines. `perf.preview_cache`.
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

        /// Change the entry cap (`perf.*_cache` in init.lua); 0 turns the cache off.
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
        node_preview_key(node, width, expand_key, "", None, 0)
    }

    pub(super) fn node_preview_key(
        node: &Node,
        width: usize,
        expand_key: Option<&str>,
        icons: &str,
        block_id: Option<u64>,
        path_hash: u64,
    ) -> Option<u64> {
        let mut h = hasher();
        hash_node(node, &mut h)?;
        block_id.hash(&mut h);
        path_hash.hash(&mut h);
        width.hash(&mut h);
        theme_gen().hash(&mut h);
        crate::image::generation().hash(&mut h);
        expand_key.hash(&mut h);
        (icons == "ascii").hash(&mut h);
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
    let mut out = vec![Line { spans: vec![], fill_bg: line.fill_bg, raw: None, priority: line.priority }];
    for s in &line.spans {
        for (i, part) in s.text.split('\n').enumerate() {
            if i > 0 {
                out.push(Line { spans: vec![], fill_bg: line.fill_bg, raw: None, priority: line.priority });
            }
            out.last_mut().unwrap().push(Span::styled(part, s.style));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_rendering_keeps_small_counts_and_caps_oversized_counts() {
        let theme = Theme::default();
        for count in [0, 1, 999, 1_000] {
            assert_eq!(render_node(&Node::Gap(count), 40, &theme, 0).len(), count);
        }
        assert_eq!(render_node(&Node::Gap(1_001), 40, &theme, 0).len(), 1_000);
        assert_eq!(render_node(&Node::Gap(usize::MAX), 40, &theme, 0).len(), 1_000);
    }

    #[test]
    fn large_list_height_materializes_only_existing_items() {
        let theme = Theme::default();
        let list = Node::List { items: vec![Line::raw("one")], selected: Some(0), focused: true, height: usize::MAX };
        assert_eq!(render_node(&list, 40, &theme, 0).len(), 1);
        let block = Node::Block {
            title: Vec::new(),
            footer: None,
            border_style: "MareBorder".into(),
            border: None,
            child: Box::new(list),
        };
        assert_eq!(render_node(&block, 40, &theme, 0).len(), 3);
    }

    #[test]
    fn a_clipped_preview_counts_its_hidden_lines_in_the_right_number() {
        let theme = Theme::default();
        let text = |lines: &[Line]| {
            lines.iter().map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>()).collect::<Vec<_>>()
        };
        let rows =
            |n: usize| Box::new(Node::Lines((0..n).map(|i| Node::Line(Line::raw(format!("row {i}")))).collect()));
        let one = text(&render_node(&Node::Clip { max: 2, tail: false, omitted: 0, child: rows(3) }, 40, &theme, 0));
        assert_eq!(one.last().unwrap(), "… 1 more line (ctrl+o to expand)");
        let two = text(&render_node(&Node::Clip { max: 2, tail: true, omitted: 0, child: rows(4) }, 40, &theme, 0));
        assert_eq!(two[0], "… 2 more lines (ctrl+o to expand)");
        let bounded =
            text(&render_node(&Node::Clip { max: 5, tail: false, omitted: 95, child: rows(5) }, 50, &theme, 0));
        assert_eq!(bounded.len(), 6);
        assert_eq!(bounded.last().unwrap(), "… 95 output lines omitted (ctrl+o for details)");
        let both = text(&render_node(&Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) }, 50, &theme, 0));
        assert_eq!(both[2], "… 3 more lines (ctrl+o to expand)");
        assert_eq!(both[3], "… 95 output lines omitted (ctrl+o for details)");

        let rebound = text(&render_node_with_expand_key(
            &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
            50,
            &theme,
            0,
            Some("Ctrl+X"),
        ));
        assert_eq!(rebound[2], "… 3 more lines (Ctrl+X to expand)");
        assert_eq!(rebound[3], "… 95 output lines omitted (Ctrl+X for details)");

        let unbound = text(&render_node_with_expand_key(
            &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
            50,
            &theme,
            0,
            None,
        ));
        assert_eq!(unbound[2], "… 3 more lines");
        assert_eq!(unbound[3], "… 95 output lines omitted");

        let ascii_theme = Theme { icons: "ascii".into(), ..Theme::default() };
        let ascii = text(&render_node_with_expand_key(
            &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
            50,
            &ascii_theme,
            0,
            Some("Ctrl+X"),
        ));
        assert_eq!(ascii[2], "... 3 more lines (Ctrl+X to expand)");
        assert_eq!(ascii[3], "... 95 output lines omitted (Ctrl+X for details)");
    }

    #[test]
    fn diff_fold_enforces_total_budget_preserves_status_and_keeps_generic_clip_strict() {
        let theme = Theme::default();
        let mut items = Vec::new();
        for i in 1..=10 {
            items.push(Node::Line(Line::raw(format!("file_{i:02}.txt"))));
            items.push(Node::Diff {
                old: String::new(),
                new: (1..=5).map(|n| format!("line_{i}_{n}\n")).collect(),
                path: Some(format!("file_{i:02}.txt")),
            });
        }
        // Generic Node::Clip must strictly cap total content lines at `max` (8 content + 1 hint = 9).
        let generic_clipped = render_node_with_expand_key(
            &Node::Clip { max: 8, tail: false, omitted: 0, child: Box::new(Node::Lines(items.clone())) },
            60,
            &theme,
            0,
            Some("Ctrl+X"),
        );
        assert_eq!(generic_clipped.len(), 9, "generic Clip must emit max(8) content lines + 1 hint");
        assert!(generic_clipped.last().unwrap().plain().contains("more lines (Ctrl+X to expand)"));

        // Node::DiffFold shares total diff budget (8 diff rows) and preserves status lines after exhaustion.
        items.push(Node::Line(Line::raw("Deleted legacy.txt")));
        let folded = render_node_with_expand_key(
            &Node::DiffFold { max: 8, child: Box::new(Node::Lines(items)) },
            60,
            &theme,
            0,
            Some("Ctrl+X"),
        );
        let plain: Vec<String> = folded.iter().map(Line::plain).collect();
        let diff_rows = plain
            .iter()
            .filter(|l| !l.starts_with("file_") && !l.starts_with("Deleted ") && !l.contains("more line"))
            .count();
        assert_eq!(diff_rows, 8, "total rendered diff rows across 10 files must stay <= 8: {plain:?}");
        assert!(!plain.iter().any(|l| l == "file_09.txt" || l == "file_10.txt"), "{plain:?}");
        assert!(plain.iter().any(|l| l == "Deleted legacy.txt"), "Deleted status must stay visible: {plain:?}");
        assert!(plain.iter().any(|l| l.contains("more lines (Ctrl+X to expand)")), "{plain:?}");
    }

    #[test]
    fn frames_play_by_the_clock_hold_still_and_sit_in_a_row() {
        let theme = Theme::default();
        let line = |s: &str| Node::Line(Line::raw(s));
        let anim = Node::Frames { frames: vec![line("a"), line("b")], ms: 1_000_000, still: Box::new(line("=")) };
        let row = Node::Row(vec![anim, line(" label"), Node::Lines(vec![line(" tail"), line("dropped")])]);
        let text = |frame| {
            render_node(&row, 40, &theme, frame)
                .iter()
                .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
        };
        // one row; the first line of each child; frame by wall clock (a 1000 s frame: still "a")
        assert_eq!(text(0), ["a label tail"]);
        assert_eq!(text(STATIC_FRAME), ["= label tail"], "reduce_motion: the still frame");
        assert!(cache::node_key(&row, 40).is_none(), "an animation is never cached");
    }

    #[test]
    fn spinner_wall_clock_advances_with_clock_and_keeps_explicit_and_static_deterministic() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static OFFSET_MS: AtomicU64 = AtomicU64::new(0);
        static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        fn mock_now() -> std::time::Instant {
            *BASE.get_or_init(std::time::Instant::now)
                + std::time::Duration::from_millis(OFFSET_MS.load(Ordering::Relaxed))
        }

        let theme = Theme::default();
        OFFSET_MS.store(0, Ordering::Relaxed);
        set_clock(mock_now);

        let g0 = spinner_glyph(&theme, WALL_CLOCK_FRAME).to_string();
        assert_eq!(g0, spinner_glyph(&theme, 0));

        // Advance mock clock by 80ms -> WALL_CLOCK_FRAME advances without changing `frame` arg!
        OFFSET_MS.store(80, Ordering::Relaxed);
        let g1 = spinner_glyph(&theme, WALL_CLOCK_FRAME).to_string();
        assert_ne!(g1, g0, "WALL_CLOCK_FRAME must advance after 80ms on animation clock");
        assert_eq!(g1, spinner_glyph(&theme, 1));

        // Explicit snapshot index 0 and STATIC_FRAME stay deterministic regardless of clock.
        assert_eq!(spinner_glyph(&theme, 0), g0);
        assert_eq!(spinner_glyph(&theme, STATIC_FRAME), theme.spinner_glyph(0, true));

        // Restore real clock for subsequent tests on this thread.
        set_clock(std::time::Instant::now);
    }

    #[test]
    fn elapsed_node_composes_in_row_and_respects_clock_and_static_mode() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static OFFSET_MS: AtomicU64 = AtomicU64::new(0);
        static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        fn mock_now() -> std::time::Instant {
            *BASE.get_or_init(std::time::Instant::now)
                + std::time::Duration::from_millis(OFFSET_MS.load(Ordering::Relaxed))
        }

        let theme = Theme::default();
        OFFSET_MS.store(0, Ordering::Relaxed);
        set_clock(mock_now);

        let sampled = anim_millis();
        let row = Node::Row(vec![
            Node::Line(Line::raw("worker · ")),
            Node::Elapsed { base_ms: 4_000, sampled_anim_ms: sampled, running: true, style: Style::named("MareDim") },
        ]);
        assert_eq!(render_node(&row, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "worker · 4s");
        assert!(cache::node_key(&row, 40).is_none(), "running Elapsed must not be cached");

        OFFSET_MS.store(61_000, Ordering::Relaxed);
        assert_eq!(render_node(&row, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "worker · 1m05s");
        assert_eq!(render_node(&row, 40, &theme, STATIC_FRAME)[0].plain(), "worker · 4s");
        assert_eq!(render_node(&row, 40, &theme, 3)[0].plain(), "worker · 7s");

        let frozen =
            Node::Elapsed { base_ms: 42_000, sampled_anim_ms: sampled, running: false, style: Style::named("MareDim") };
        assert_eq!(render_node(&frozen, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "42s");
        assert!(cache::node_key(&frozen, 40).is_some(), "frozen Elapsed is cacheable");

        set_clock(std::time::Instant::now);
    }

    #[test]
    fn code_diff_and_unified_nodes_cache_across_repeated_renders_and_invalidate_on_theme_change() {
        let theme = Theme::default();
        let lang = "rs".to_string();
        let code_body = (0..120)
            .map(|i| format!("// uniq_731_render_test\nfn item_{i}() -> usize {{ {i} }}\n"))
            .collect::<String>();
        let code = Node::Code { code: code_body.clone(), lang: lang.clone() };
        let diff_old = (0..80).map(|i| format!("// uniq_731\nlet v{i} = {i};\n")).collect::<String>();
        let diff_new = (0..80).map(|i| format!("// uniq_731\nlet v{i} = {};\n", i + 1)).collect::<String>();
        let diff = Node::Diff { old: diff_old.clone(), new: diff_new.clone(), path: Some("lib_731.rs".into()) };
        let unified_src = (0..80)
            .map(|i| format!("@@ -{},1 +{},1 @@\n-old_731_{i}\n+new_731_{i}\n", i + 1, i + 1))
            .collect::<String>();
        let unified = Node::Unified { diff: unified_src.clone(), path: Some("u_731.rs".into()), lines: Some(120) };

        let t0 = std::time::Instant::now();
        let c1 = render_node(&code, 80, &theme, 0);
        let d1 = render_node(&diff, 80, &theme, 0);
        let u1 = render_node(&unified, 80, &theme, 0);
        let cold = t0.elapsed();

        assert_eq!(
            cache::CODE_DIFF.get_or_insert(cache::code_diff_key(0, &(&code_body, &lang), 80, &theme), || {
                panic!("Code render must hit CODE_DIFF cache")
            }),
            c1
        );
        assert_eq!(
            cache::CODE_DIFF.get_or_insert(
                cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &theme),
                || panic!("Diff render must hit CODE_DIFF cache"),
            ),
            d1
        );
        assert_eq!(
            cache::CODE_DIFF.get_or_insert(
                cache::code_diff_key(2, &(&unified_src, Some("u_731.rs"), &Some(120usize)), 80, &theme),
                || panic!("Unified render must hit CODE_DIFF cache"),
            ),
            u1
        );

        let t1 = std::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(render_node(&code, 80, &theme, 0), c1);
            assert_eq!(render_node(&diff, 80, &theme, 0), d1);
            assert_eq!(render_node(&unified, 80, &theme, 0), u1);
        }
        let warm_per_round = t1.elapsed() / 20;
        eprintln!("[#731 cache] cold_3={cold:?} warm_3_avg={warm_per_round:?}");

        // Changing width, icons, or color_mode must miss cleanly and produce width/theme-accurate output.
        let base_diff_key = cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &theme);
        let base_code_key = cache::code_diff_key(0, &(&code_body, &lang), 80, &theme);
        let ascii_theme = Theme { icons: "ascii".into(), ..Default::default() };
        assert_ne!(
            cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &ascii_theme),
            base_diff_key
        );
        let c_narrow = render_node(&code, 16, &theme, 0);
        assert_ne!(c_narrow, c1);

        // Mutating any style consulted by code/diff renderers via `set_style` (without bumping
        // `theme_gen()`) must invalidate `code_diff_key`.
        for slot in [
            "md.code_block",
            "MareCodeBlock",
            "MareText",
            "MareDim",
            "MareMuted",
            "MareAccent",
            "MareDiffAddText",
            "MareDiffDeleteText",
        ] {
            let mut t = Theme::default();
            t.set_style(slot, Style::new().fg(Color::Rgb(0x12, 0x34, 0x56)).bg(Color::Rgb(0x65, 0x43, 0x21)));
            assert_ne!(
                cache::code_diff_key(0, &(&code_body, &lang), 80, &t),
                base_code_key,
                "mutating `{slot}` via set_style must change code_diff_key"
            );
            assert_ne!(
                cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &t),
                base_diff_key,
                "mutating `{slot}` via set_style must change diff cache key"
            );
        }
        let mut add_text_theme = Theme::default();
        add_text_theme.set_style("MareDiffAddText", Style::new().fg(Color::Rgb(0xab, 0xcd, 0xef)));
        assert_ne!(render_node(&diff, 80, &add_text_theme, 0), d1);
    }

    #[test]
    fn code_diff_cache_holds_over_128_diffs_without_evicting_first_entries() {
        let theme = Theme::default();
        let make = |i: usize| Node::Diff {
            old: format!("let a_{i}: usize = {i};\n"),
            new: format!("let a_{i}: usize = {};\n", i + 1),
            path: Some(format!("src/m_{i}.rs")),
        };
        for i in 0..160 {
            let _ = render_node(&make(i), 80, &theme, 0);
        }
        for i in [0usize, 64, 128, 159] {
            let d = make(i);
            let Node::Diff { old, new, path } = &d else { unreachable!() };
            let key = cache::code_diff_key(1, &(old, new, path.as_deref()), 80, &theme);
            let _ = cache::CODE_DIFF.get_or_insert(key, || panic!("diff {i} must stay in CODE_DIFF cache (>128)"));
        }
    }

    #[test]
    fn clip_hints_are_truncated_to_pane_width_and_tail_clip_aligns_logical_lines() {
        let theme = Theme::default();
        // 1. Inside an indent prefix (2 cells) at width 36, clip hint must fit within 34 cells
        //    so total line width <= 36 (no terminal soft-wrap onto column 0).
        let child = Node::Lines((1..=8).map(|i| Node::Line(Line::raw(format!("line {i}")))).collect());
        let clipped = render_node_with_expand_key(
            &Node::Indent {
                first: vec![Span::raw("  ")],
                rest: vec![Span::raw("  ")],
                child: Box::new(Node::Clip { max: 2, tail: false, omitted: 0, child: Box::new(child) }),
            },
            36,
            &theme,
            0,
            Some("Ctrl+O"),
        );
        for l in &clipped {
            assert!(l.width() <= 36, "clipped hint exceeded pane width 36 (w={}): {:?}", l.width(), l.plain());
        }
        let hint_row = clipped.last().unwrap().plain();
        assert!(hint_row.starts_with("  … 6 more lines"), "{clipped:?}");

        // 2. Tail clip keeps whole wrapped logical lines instead of starting mid-logical line.
        let tail_child = Node::Lines(vec![
            Node::Paragraph {
                line: Line::raw("alpha_word_1 alpha_word_2 alpha_word_3 alpha_word_4"),
                indent: vec![],
                hard_wrap: false,
            },
            Node::Line(Line::raw("final row")),
        ]);
        let tail_clipped = render_node_with_expand_key(
            &Node::Clip { max: 2, tail: true, omitted: 0, child: Box::new(tail_child) },
            20,
            &theme,
            0,
            Some("Ctrl+O"),
        );
        let tail_plain: Vec<String> = tail_clipped.iter().map(Line::plain).collect();
        // First paragraph wraps into 3 rows at width 20; skipping whole logical lines leaves only "final row".
        assert!(
            tail_plain.iter().any(|l| l.contains("final row"))
                && !tail_plain.iter().any(|l| l.contains("alpha_word_4")),
            "tail clip must not start mid-logical line: {tail_plain:?}"
        );
    }
}
