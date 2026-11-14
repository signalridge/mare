//! Streaming: the stable split of a growing message and [`StreamingMarkdown`], which caches the
//! completed blocks and re-renders only the tail.

use super::*;

/// Returns the byte index at which `src` can be split so that the prefix consists only of
/// completed blocks (split happens right after a blank line outside any code fence, and the next
/// block does not look like a continuation of a list / quote / indented content).
pub fn stable_split(src: &str) -> usize {
    let mut fence: Option<(char, usize)> = None;
    let mut split = 0;
    let mut offset = 0;
    let mut prev_blank = false;
    let mut blank_end = 0;
    for line in src.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        let content = line.trim_end_matches(['\n', '\r']);
        let trimmed = content.trim_start();
        let indent = content.len() - trimmed.len();
        if prev_blank && fence.is_none() && complete && !trimmed.is_empty() && indent == 0 && !is_continuation(trimmed)
        {
            split = blank_end;
        }
        if indent < 4 {
            let fc = trimmed.chars().next();
            if let Some(c @ ('`' | '~')) = fc {
                let n = trimmed.chars().take_while(|&x| x == c).count();
                if n >= 3 {
                    match fence {
                        None => fence = Some((c, n)),
                        Some((fc, fnn)) if fc == c && n >= fnn && trimmed[n..].trim().is_empty() => fence = None,
                        _ => {}
                    }
                }
            }
        }
        offset += line.len();
        prev_blank = complete && trimmed.is_empty() && fence.is_none();
        if prev_blank {
            blank_end = offset;
        }
    }
    split
}

fn is_continuation(t: &str) -> bool {
    if t.starts_with('>') || t.starts_with('|') {
        return true;
    }
    let b = t.as_bytes();
    if matches!(b[0], b'-' | b'*' | b'+') && (b.len() == 1 || b[1] == b' ') {
        return true;
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && matches!(b.get(digits), Some(b'.') | Some(b')'))
}

/// Incremental renderer for a growing markdown message. The rendered lines of the stable prefix
/// (completed blocks) are cached per width; only the tail block is re-rendered on every update.
#[derive(Default)]
pub struct StreamingMarkdown {
    text: String,
    cache_src_len: usize,
    cache_width: usize,
    cache: Vec<Line>,
    /// footnote definitions of the stable prefix: shown after the tail, not part of `cache`
    cache_notes: Vec<Line>,
    /// [`super::image::generation`] the cache was built under (pictures at that size)
    cache_images: u64,
    cache_theme: Option<Theme>,
    cache_theme_gen: u64,
    /// The tail and notes for an unchanged frame; unstable images must never enter this cache.
    frame: Option<Vec<Line>>,
    highlight: super::super::highlight::StreamingHighlight,
}

impl StreamingMarkdown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_text(&mut self, src: &str) {
        if self.text != src {
            self.frame = None;
            if !src.starts_with(&self.text) {
                self.highlight = Default::default();
            }
        }
        if !src.starts_with(&self.text[..self.cache_src_len.min(self.text.len())]) {
            self.cache_src_len = 0;
            self.cache.clear();
            self.cache_notes.clear();
        }
        self.text = src.to_string();
    }

    pub fn push(&mut self, delta: &str) {
        if !delta.is_empty() {
            self.frame = None;
        }
        self.text.push_str(delta);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Release rendered lines (committed blocks keep only their source; Ctrl+T re-renders).
    pub fn drop_cache(&mut self) {
        self.cache = Vec::new();
        self.cache_notes = Vec::new();
        self.cache_src_len = 0;
        self.cache_width = 0;
        self.cache_theme = None;
        self.frame = None;
        self.highlight = Default::default();
    }

    /// Lines (from the last `render`) that belong to the stable prefix and won't change.
    pub fn stable_lines(&self) -> usize {
        self.cache.len()
    }

    /// Rows the first `src` bytes render to at `width` (resize: committed rows from the
    /// committed source position). Footnotes are not counted: they stay below the tail.
    pub fn rows_for(&self, src: usize, width: usize, theme: &Theme) -> usize {
        let src = src.min(self.text.len());
        if src == 0 { 0 } else { render_parts(&self.text[..src], width, theme).0.len() }
    }

    /// Source bytes covered by [`StreamingMarkdown::stable_lines`] (completed top-level blocks).
    pub fn stable_src(&self) -> usize {
        self.cache_src_len
    }

    pub fn render(&mut self, width: usize, theme: &Theme) -> Vec<Line> {
        self.render_from(width, theme, 0)
    }

    /// The rendered rows from row `skip` on — what a streaming block still shows live once its
    /// first `skip` rows are in the scrollback. Only the source after the stable prefix is
    /// scanned and parsed, and only the rows asked for are copied (SPEC §6.7).
    pub fn render_from(&mut self, width: usize, theme: &Theme, skip: usize) -> Vec<Line> {
        if super::image::layout_pass_active() && mare_shared::markdown::has_images(&self.text) {
            return render_markdown(&self.text, width, theme).into_iter().skip(skip).collect();
        }
        // a stable split is right after a blank line outside any fence, where the scanner's
        // state is fresh: scanning on from the cached split finds the same later splits
        let images = super::image::generation();
        let theme_gen = mare_shared::style::theme_gen();
        let fresh = width == self.cache_width
            && images == self.cache_images
            && theme_gen == self.cache_theme_gen
            && self.cache_theme.as_ref() == Some(theme);
        if fresh && let Some(rest) = &self.frame {
            return self.cache.iter().chain(rest).skip(skip).cloned().collect();
        }
        let from = if fresh { self.cache_src_len.min(self.text.len()) } else { 0 };
        let split = from + stable_split(&self.text[from..]);
        let waited = super::image::unsettled();
        if !fresh || split < self.cache_src_len {
            (self.cache, self.cache_notes) =
                if split == 0 { Default::default() } else { render_parts(&self.text[..split], width, theme) };
            self.cache_src_len = split;
            self.cache_width = width;
            self.cache_images = images;
            self.cache_theme = Some(theme.clone());
            self.cache_theme_gen = theme_gen;
        } else if split > self.cache_src_len {
            // only the newly completed blocks are parsed; earlier blocks stay cached (SPEC §6.7)
            let (more, notes) = render_parts(&self.text[self.cache_src_len..split], width, theme);
            join_blocks(&mut self.cache, more);
            join_blocks(&mut self.cache_notes, notes);
            self.cache_src_len = split;
        }
        // a picture of the stable prefix is still being prepared: its placeholder is in the
        // cache — build it all again next time (it's only kept for this frame)
        if super::image::unsettled() != waited {
            self.cache_width = 0;
        }
        // footnotes stay after the growing tail: at the end of the answer (SPEC §6.5.3)
        let (tail, tail_notes) = render_parts_streaming(&self.text[split..], width, theme, Some(&mut self.highlight));
        let mut rest = tail;
        let mut notes = self.cache_notes.clone();
        join_blocks(&mut notes, tail_notes);
        join_blocks(&mut rest, notes);
        if !self.cache.is_empty() && !rest.is_empty() {
            rest.insert(0, Line::empty());
        }
        if super::image::unsettled() == waited {
            let frame = self.frame.insert(rest);
            self.cache.iter().chain(frame.iter()).skip(skip).cloned().collect()
        } else {
            self.frame = None;
            self.cache.iter().chain(rest.iter()).skip(skip).cloned().collect()
        }
    }
}
