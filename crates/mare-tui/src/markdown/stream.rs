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
                        None if c == '~' || !trimmed[n..].contains('`') => fence = Some((c, n)),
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

/// Incremental state for a top-level append-only open code fence in the unstable tail.
struct OpenFence {
    header_end: usize,
    scan_from: usize,
    fence_char: char,
    fence_len: usize,
    lang: String,
    card_style: super::code::CodeCardStyle,
    nw: usize,
    completed_cards: Vec<Line>,
    completed_src: usize,
    highlight: super::super::highlight::StreamingHighlight,
}

fn contains_closing_fence(slice: &str, fc: char, flen: usize) -> bool {
    for line in slice.split('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        if indent <= 3 {
            let n = trimmed.bytes().take_while(|&b| b == fc as u8).count();
            if n >= flen && trimmed[n..].trim_matches([' ', '\t']).is_empty() {
                return true;
            }
        }
    }
    false
}

fn try_open_fence(tail: &str) -> Option<(char, usize, String, usize)> {
    if tail.contains('\r') || tail.contains('\0') {
        return None;
    }
    let nl = tail.find('\n')?;
    let first_line = &tail[..nl];
    let first_byte = *first_line.as_bytes().first()?;
    if first_byte != b'`' && first_byte != b'~' {
        return None;
    }
    let fc = first_byte as char;
    let flen = first_line.bytes().take_while(|&b| b == first_byte).count();
    if flen < 3 {
        return None;
    }
    let info = &first_line[flen..];
    if fc == '`' && info.contains('`') {
        return None;
    }
    if info.contains('\\') || info.contains('&') {
        return None;
    }
    let header_end = nl + 1;
    if contains_closing_fence(&tail[header_end..], fc, flen) {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_string();
    Some((fc, flen, lang, header_end))
}

/// A paragraph piece rendered on its own after a cut continues the row above (cuts are at spaces).
const PARA_CONT: SoftWrap = SoftWrap { space: true, indent: 0, pad: 0 };
/// Incremental renderer for a growing markdown message. The rendered lines of the stable prefix
/// (completed blocks) are cached per width; only the tail block is re-rendered on every update.
struct OpenParagraph {
    start: usize,
    committed: usize,
    scan_from: usize,
    next_cut_at: usize,
    strip_lead_space: bool,
    prefix: Vec<Line>,
    tail: Option<Vec<Line>>,
}

struct OpenList {
    start: usize,
    marker: u8,
    committed: usize,
    scan_from: usize,
    prefix: Vec<Line>,
    tail: Option<Vec<Line>>,
}

#[derive(Clone, Copy)]
enum RenderSlice {
    Skip(usize),
    Last(usize),
}

fn tail_scan_from(text: &str, start: usize, back_lines: usize) -> usize {
    let mut end = text.len();
    for _ in 0..back_lines {
        let Some(rel) = text[start..end].rfind('\n') else {
            return start;
        };
        end = start + rel;
    }
    end
}

fn starts_plain_paragraph(tail: &str) -> bool {
    let first_line = tail.split('\n').next().unwrap_or("");
    let trimmed = first_line.trim_start_matches(' ');
    let indent = first_line.len() - trimmed.len();
    if indent >= 4 || trimmed.is_empty() || trimmed.starts_with('\t') {
        return false;
    }
    let trimmed_end = trimmed.trim_end_matches([' ', '\t']);
    if trimmed_end.bytes().filter(|&c| c != b' ').all(|c| c == b'_')
        && trimmed_end.bytes().filter(|&c| c == b'_').count() >= 3
    {
        return false;
    }
    let b = trimmed.as_bytes()[0];
    if matches!(b, b'#' | b'>' | b'-' | b'*' | b'+' | b'`' | b'~' | b'|' | b'<' | b'[') {
        return false;
    }
    if b.is_ascii_digit() {
        let rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.starts_with('.') || rest.starts_with(')') {
            return false;
        }
    }
    true
}

fn safe_para_cut_tail(tail: &str) -> bool {
    if starts_plain_paragraph(tail) {
        return true;
    }
    tail.starts_with('`') && !tail.starts_with("```") && !tail.starts_with("` ")
}

fn contains_para_hazard(s: &str) -> bool {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(b, b'\r' | b'\0' | b'[' | b']' | b'<' | b'>' | b'!' | b'~' | b'$' | b'\\' | b'&') {
            return true;
        }
        if b == b'\n' {
            let after = &s[idx + 1..];
            if after.starts_with('\n') {
                return true;
            }
            let trimmed = after.trim_start_matches(' ');
            let indent = after.len() - trimmed.len();
            if indent >= 4 || trimmed.is_empty() {
                // If line ends right after `\n`, wait conservatively only when a new line starts;
                // an empty trailing slice after `\n` will be re-checked when `scan_from` stays at `\n`.
                if after.starts_with([' ', '\t', '\n']) {
                    return true;
                }
            } else if let Some(&nb) = trimmed.as_bytes().first() {
                if matches!(nb, b'=' | b'-' | b'#' | b'>' | b'*' | b'+' | b'`' | b'~' | b'|' | b'<' | b'[') {
                    return true;
                }
                if nb.is_ascii_digit() {
                    let rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
                    if rest.starts_with('.') || rest.starts_with(')') {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Collect safe byte cut candidates `(cut, next_word_end)` in the prefix `rem[..<=1024]`
/// where `rem[cut - 1] == b' '`, `rem[cut]` starts a non-empty word, and both `rem[..cut]` and
/// `rem[..next_word_end]` have balanced inline backtick / `*` / `_` state.
fn collect_safe_para_cuts(tail: &str) -> Vec<(usize, usize)> {
    let bytes = tail.as_bytes();
    let window = bytes.len().min(2048);
    if window < 512 {
        return Vec::new();
    }
    let limit = window.saturating_sub(64);
    let min_cut = 256usize;
    let mut i = 0usize;
    let mut bt: Option<usize> = None;
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut neutral_cuts: Vec<usize> = Vec::new();
    let is_ws = |b: u8| b.is_ascii_whitespace();
    let is_punct = |b: u8| b.is_ascii_punctuation();

    while i < window {
        let b = bytes[i];
        if let Some(open_len) = bt {
            if b == b'`' {
                let mut run = 1usize;
                while i + run < bytes.len() && bytes[i + run] == b'`' {
                    run += 1;
                }
                if run == open_len {
                    bt = None;
                }
                i += run;
                continue;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'\r' | b'\0' | b'[' | b']' | b'<' | b'>' | b'!' | b'~' | b'$' | b'\\' | b'&') {
            break;
        }
        if b == b'`' {
            let mut run = 1usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            bt = Some(run);
            i += run;
            continue;
        }
        if b == b'*' || b == b'_' {
            let mut run = 1usize;
            while i + run < bytes.len() && bytes[i + run] == b {
                run += 1;
            }
            if run > 2 {
                break;
            }
            let prev = if i > 0 { bytes[i - 1] } else { b' ' };
            let next = if i + run < bytes.len() { bytes[i + run] } else { b' ' };
            if !prev.is_ascii() || !next.is_ascii() {
                break;
            }
            if !(b == b'_' && prev.is_ascii_alphanumeric() && next.is_ascii_alphanumeric()) {
                let left = !is_ws(next) && (!is_punct(next) || is_ws(prev) || is_punct(prev));
                let right = !is_ws(prev) && (!is_punct(prev) || is_ws(next) || is_punct(next));
                if right && stack.last() == Some(&(b, run)) {
                    stack.pop();
                } else if left {
                    stack.push((b, run));
                } else if right {
                    break;
                }
            }
            i += run;
            continue;
        }
        if b == b' ' && i > 0 && !is_ws(bytes[i - 1]) && stack.is_empty() {
            neutral_cuts.push(i);
        }
        i += 1;
    }

    let mut candidates = Vec::new();
    for w in neutral_cuts.windows(2) {
        let sp = w[0];
        let next_sp = w[1];
        if sp >= min_cut && sp < limit && next_sp > sp + 1 && !is_ws(bytes[sp + 1]) {
            candidates.push((sp + 1, next_sp));
        }
    }
    candidates
}

fn try_open_list_marker(tail: &str) -> Option<u8> {
    let b = tail.as_bytes();
    let m = *b.first()?;
    if !matches!(m, b'-' | b'*' | b'+') || b.get(1) != Some(&b' ') {
        return None;
    }
    if b.get(2).is_none_or(|&c| matches!(c, b' ' | b'-' | b'*' | b'+' | b'\n' | b'\r')) {
        return None;
    }
    if contains_list_hazard(tail, m) {
        return None;
    }
    Some(m)
}

fn contains_list_hazard(s: &str, marker: u8) -> bool {
    if s.contains("```") || s.contains("~~~") {
        return true;
    }
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(b, b'\r' | b'\0' | b'[' | b']' | b'<' | b'>' | b'!' | b'~' | b'\\' | b'&') {
            return true;
        }
        if b == b'\n' {
            let after = &s[idx + 1..];
            if after.starts_with('\n') {
                return true;
            }
            if after.starts_with("    ") || after.starts_with('\t') {
                return true;
            }
            let trimmed = after.trim_start_matches(' ');
            if after.len() > trimmed.len() && trimmed.starts_with(['\n', '\r']) {
                return true;
            }
            if let Some(&nb) = trimmed.as_bytes().first() {
                if matches!(nb, b'=' | b'#' | b'>' | b'|' | b'<' | b'[' | b'_') {
                    return true;
                }
                if nb.is_ascii_digit() {
                    let rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
                    if rest.starts_with(['.', ')']) {
                        return true;
                    }
                }
                if matches!(nb, b'-' | b'*' | b'+') {
                    let rest = &trimmed.as_bytes()[1..];
                    if nb != marker
                        || rest.first().is_some_and(|&c| c == nb)
                        || (rest.first() == Some(&b' ')
                            && rest.get(1).is_some_and(|&c| matches!(c, b'-' | b'*' | b' ')))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn collect_render_slice(
    cache: &[Line],
    lead_blank: bool,
    prefix: &[Line],
    tail: &[Line],
    slice: RenderSlice,
) -> Vec<Line> {
    let total = cache.len() + usize::from(lead_blank) + prefix.len() + tail.len();
    let skip = match slice {
        RenderSlice::Skip(s) => s,
        RenderSlice::Last(n) => total.saturating_sub(n),
    };
    let blank_slice = if lead_blank { std::slice::from_ref(const { &Line::EMPTY }) } else { &[] };
    cache.iter().chain(blank_slice.iter()).chain(prefix.iter()).chain(tail.iter()).skip(skip).cloned().collect()
}

fn is_delim_prefix(s: &str) -> bool {
    let t = s.trim_matches([' ', '\t', '\r', '\n']);
    !t.is_empty()
        && t.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
        && t.bytes().any(|b| matches!(b, b'-' | b'|' | b':'))
}

fn is_valid_table_delim(s: &str) -> bool {
    let t = s.trim_matches([' ', '\t', '\r', '\n']);
    if !t.contains('-') || !t.contains('|') {
        return false;
    }
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = 0usize;
    for part in inner.split('|') {
        let cell = part.trim_matches([' ', '\t']);
        if cell.is_empty() {
            return false;
        }
        let body = cell.strip_prefix(':').unwrap_or(cell);
        let body = body.strip_suffix(':').unwrap_or(body);
        if body.is_empty() || !body.bytes().all(|b| b == b'-') {
            return false;
        }
        cells += 1;
    }
    cells > 0
}

fn step_fence_line(line: &str, offset: usize, fence: &mut Option<(char, usize)>, para_start: &mut usize) {
    let complete = line.ends_with('\n');
    let content = line.trim_end_matches(['\n', '\r']);
    let trimmed = content.trim_start();
    let indent = content.len() - trimmed.len();
    let mut toggled_fence = false;
    if indent < 4 {
        let fc = trimmed.chars().next();
        if let Some(c @ ('`' | '~')) = fc {
            let n = trimmed.chars().take_while(|&x| x == c).count();
            if n >= 3 {
                match *fence {
                    None if c == '~' || !trimmed[n..].contains('`') => {
                        *fence = Some((c, n));
                        toggled_fence = true;
                    }
                    Some((fc, fnn)) if fc == c && n >= fnn && trimmed[n..].trim().is_empty() => {
                        *fence = None;
                        *para_start = offset + line.len();
                        toggled_fence = true;
                    }
                    _ => {}
                }
            }
        }
    }
    if !toggled_fence && fence.is_none() && complete && trimmed.is_empty() {
        *para_start = offset + line.len();
    }
}

fn pipe_table_hold_len(src: &str, para_start: usize, visible_end: usize) -> usize {
    if visible_end <= para_start {
        return visible_end;
    }
    let block = &src[para_start..visible_end];
    let Some(nl0) = block.find('\n') else {
        let l0_trim = block.trim_end_matches('\r').trim_start();
        return if l0_trim.starts_with('|') { para_start } else { visible_end };
    };
    let line0 = &block[..nl0 + 1];
    let rest1 = &block[nl0 + 1..];
    if rest1.is_empty() {
        let l0_trim = line0.trim_end_matches(['\n', '\r']).trim_start();
        return if l0_trim.starts_with('|') { para_start } else { visible_end };
    }
    let Some(nl1) = rest1.find('\n') else {
        let l0_trim = line0.trim_end_matches(['\n', '\r']).trim_start();
        let l1_trim = rest1.trim_start();
        return if l0_trim.contains('|') && is_delim_prefix(l1_trim) { para_start } else { visible_end };
    };
    let line1 = &rest1[..nl1 + 1];
    let rest2 = &rest1[nl1 + 1..];
    if rest2.is_empty() {
        return visible_end;
    }
    if line0.contains('|') && is_valid_table_delim(line1) {
        let (last_rel_in_rest2, last_line) = match rest2.rfind('\n') {
            None => (0, rest2),
            Some(p) if p + 1 == rest2.len() => return visible_end,
            Some(p) => (p + 1, &rest2[p + 1..]),
        };
        if !last_line.ends_with('\n') && last_line.trim_start().starts_with('|') {
            return para_start + (nl0 + 1) + (nl1 + 1) + last_rel_in_rest2;
        }
    }
    visible_end
}

/// Incremental scanner state for `streaming_hold_len`: caches fence/paragraph boundaries across
/// complete lines, safe inline-backtick checkpoints within the trailing block, and the last
/// computed `visible_end` for unchanged renders.
#[derive(Default)]
struct HoldScanCache {
    scanned_complete_len: usize,
    fence: Option<(char, usize)>,
    para_start: usize,
    inert_line_start: Option<usize>,
    inert_checked_len: usize,
    inline_para_start: usize,
    inline_pos: usize,
    inline_open_bt: Option<(usize, usize)>,
    cached_result: Option<(usize, bool, usize)>,
    #[cfg(test)]
    fence_scan_bytes: usize,
    #[cfg(test)]
    inline_scan_bytes: usize,
    #[cfg(test)]
    cache_hits: usize,
}

impl HoldScanCache {
    fn invalidate_result(&mut self) {
        self.cached_result = None;
    }

    fn reset(&mut self) {
        #[cfg(test)]
        let (fsb, isb, hits) = (self.fence_scan_bytes, self.inline_scan_bytes, self.cache_hits);
        *self = Self::default();
        #[cfg(test)]
        {
            self.fence_scan_bytes = fsb;
            self.inline_scan_bytes = isb;
            self.cache_hits = hits;
        }
    }

    fn visible_end(&mut self, src: &str, finished: bool) -> usize {
        if let Some((len, cached_finished, end)) = self.cached_result
            && len == src.len()
            && cached_finished == finished
        {
            #[cfg(test)]
            {
                self.cache_hits += 1;
            }
            return end;
        }
        let end = if finished { src.len() } else { self.compute_hold_len(src) };
        self.cached_result = Some((src.len(), finished, end));
        end
    }

    fn compute_hold_len(&mut self, src: &str) -> usize {
        if src.is_empty() {
            return 0;
        }
        let mut offset = self.scanned_complete_len.min(src.len());
        let mut fence = self.fence;
        let mut para_start = self.para_start;
        let skip_inert_tail = if self.inert_line_start == Some(offset) {
            let delta = &src[self.inert_checked_len.min(src.len())..];
            #[cfg(test)]
            {
                self.fence_scan_bytes += delta.len();
            }
            if !delta.contains('\n') {
                self.inert_checked_len = src.len();
                true
            } else {
                self.inert_line_start = None;
                false
            }
        } else {
            false
        };
        if !skip_inert_tail {
            let tail = &src[offset..];
            #[cfg(test)]
            {
                self.fence_scan_bytes += tail.len();
            }
            let mut last_incomplete: Option<(usize, &str)> = None;
            for line in tail.split_inclusive('\n') {
                let line_off = offset;
                step_fence_line(line, line_off, &mut fence, &mut para_start);
                offset += line.len();
                if line.ends_with('\n') {
                    self.scanned_complete_len = offset;
                    self.fence = fence;
                    self.para_start = para_start;
                    last_incomplete = None;
                } else {
                    last_incomplete = Some((line_off, line));
                }
            }
            if let Some((line_off, line)) = last_incomplete
                && line_off == self.scanned_complete_len
            {
                let content = line.trim_end_matches('\r');
                let trimmed = content.trim_start();
                let indent = content.len() - trimmed.len();
                if !trimmed.is_empty() && (indent >= 4 || !trimmed.starts_with(['`', '~'])) {
                    self.inert_line_start = Some(line_off);
                    self.inert_checked_len = src.len();
                } else {
                    self.inert_line_start = None;
                }
            } else {
                self.inert_line_start = None;
            }
        }
        if fence.is_some() {
            return src.len();
        }

        // 1. Hold unclosed inline-code backtick run in the trailing paragraph/block.
        let use_inline_cache = self.fence.is_none();
        let (mut i, mut open_bt) = if use_inline_cache {
            if self.inline_para_start != para_start || self.inline_pos < para_start {
                self.inline_para_start = para_start;
                self.inline_pos = para_start;
                self.inline_open_bt = None;
            }
            (self.inline_pos, self.inline_open_bt)
        } else {
            (para_start, None)
        };
        let bytes = src.as_bytes();
        #[cfg(test)]
        {
            self.inline_scan_bytes += bytes.len().saturating_sub(i);
        }
        let mut safe_pos = i;
        let mut safe_open_bt = open_bt;
        while i < bytes.len() {
            if bytes[i] == b'\\' && open_bt.is_none() {
                if i + 1 < bytes.len() {
                    i += 2;
                    safe_pos = i;
                    safe_open_bt = open_bt;
                    continue;
                }
                break;
            }
            if bytes[i] == b'`' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let run = i - start;
                match open_bt {
                    None => open_bt = Some((start, run)),
                    Some((_, open_run)) if open_run == run => open_bt = None,
                    Some(_) => {}
                }
                if i < bytes.len() {
                    safe_pos = i;
                    safe_open_bt = open_bt;
                }
                continue;
            }
            i += 1;
            safe_pos = i;
            safe_open_bt = open_bt;
        }
        if use_inline_cache {
            self.inline_para_start = para_start;
            self.inline_pos = safe_pos;
            self.inline_open_bt = safe_open_bt;
        }

        let mut visible_end = src.len();
        if let Some((abs_bt, run)) = open_bt {
            let rel_bt = abs_bt - para_start;
            let tail_slice = &src[para_start..];
            let line_start = tail_slice[..rel_bt].rfind('\n').map_or(0, |p| p + 1);
            let prefix = &tail_slice[line_start..rel_bt];
            let at_line_start = prefix.len() <= 3 && prefix.bytes().all(|b| b == b' ');
            let only_leading_fence_prefix = at_line_start && run < 3 && rel_bt + run == tail_slice.len();
            if !only_leading_fence_prefix {
                visible_end = abs_bt;
            }
        }

        // 2. Hold incomplete pipe-table headers/delimiters (and mid-stream pipe rows) until complete.
        pipe_table_hold_len(src, para_start, visible_end)
    }
}

pub struct StreamingMarkdown {
    text: String,
    finished: bool,
    link_doc_id: u32,
    cache_src_len: usize,
    cache_width: usize,
    cache: Vec<Line>,
    /// footnote definitions of the stable prefix: shown after the tail, not part of `cache`
    cache_notes: Vec<Line>,
    /// [`super::image::generation`] the cache was built under (pictures at that size)
    cache_images: u64,
    cache_theme: Option<Theme>,
    cache_theme_gen: u64,
    /// Monotonic counter bumped when any cached prefix (`cache`, `open_para`, `open_list`) clears.
    prefix_epoch: u64,
    /// The tail and notes for an unchanged frame; unstable images must never enter this cache.
    frame: Option<Vec<Line>>,
    hold_cache: HoldScanCache,
    open_fence: Option<OpenFence>,
    open_para: Option<OpenParagraph>,
    open_list: Option<OpenList>,
    highlight: super::super::highlight::StreamingHighlight,
}

impl Default for StreamingMarkdown {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingMarkdown {
    pub fn new() -> Self {
        Self::with_doc_id(next_md_doc_id())
    }

    /// Construct a streaming renderer bound to a deterministic document ID (such as
    /// [`super::doc_id_for_block`]) so OSC 8 link identity survives replacement and transition to
    /// static `Node::Markdown` / `Node::PresentedMarkdown`.
    pub fn with_doc_id(link_doc_id: u32) -> Self {
        Self {
            text: String::new(),
            finished: false,
            link_doc_id: if link_doc_id == 0 { next_md_doc_id() } else { link_doc_id },
            cache_src_len: 0,
            cache_width: 0,
            cache: Vec::new(),
            cache_notes: Vec::new(),
            cache_images: 0,
            cache_theme: None,
            cache_theme_gen: 0,
            prefix_epoch: 0,
            frame: None,
            hold_cache: HoldScanCache::default(),
            open_fence: None,
            open_para: None,
            open_list: None,
            highlight: Default::default(),
        }
    }

    pub fn set_finished(&mut self, finished: bool) {
        if self.finished != finished {
            self.finished = finished;
            self.frame = None;
            self.hold_cache.invalidate_result();
            if let Some(p) = &mut self.open_para {
                p.tail = None;
            }
            if let Some(l) = &mut self.open_list {
                l.tail = None;
            }
        }
    }

    pub fn set_text(&mut self, src: &str) {
        if self.text == src {
            return;
        }
        self.frame = None;
        self.hold_cache.invalidate_result();
        if let Some(p) = &mut self.open_para {
            p.tail = None;
        }
        if let Some(l) = &mut self.open_list {
            l.tail = None;
        }
        if !src.starts_with(&self.text) {
            self.hold_cache.reset();
            self.highlight = Default::default();
            self.open_fence = None;
            if self.open_para.take().is_some() || self.open_list.take().is_some() {
                self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
            }
        }
        if !src.starts_with(&self.text[..self.cache_src_len.min(self.text.len())]) {
            self.cache_src_len = 0;
            self.cache.clear();
            self.cache_notes.clear();
            self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
        }
        self.text = src.to_string();
    }

    pub fn push(&mut self, delta: &str) {
        if !delta.is_empty() {
            self.frame = None;
            self.hold_cache.invalidate_result();
            if let Some(p) = &mut self.open_para {
                p.tail = None;
            }
            if let Some(l) = &mut self.open_list {
                l.tail = None;
            }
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
        self.hold_cache.reset();
        self.open_fence = None;
        self.open_para = None;
        self.open_list = None;
        self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
        self.highlight = Default::default();
    }

    /// Lines (from the last `render`) that belong to the stable prefix and won't change.
    pub fn stable_lines(&self) -> usize {
        self.cache.len()
    }

    /// Epoch bumped whenever any incremental prefix buffer (`cache`, `open_para`, `open_list`) clears.
    pub fn prefix_epoch(&self) -> u64 {
        self.prefix_epoch
    }

    /// Number of rendered prefix lines currently frozen across `cache`, optional lead blank, and
    /// active incremental open-block prefix (`open_para` / `open_list`).
    pub fn frozen_prefix_lines(&self) -> usize {
        let extra = self
            .open_para
            .as_ref()
            .map(|p| p.prefix.len())
            .or_else(|| self.open_list.as_ref().map(|l| l.prefix.len()))
            .unwrap_or(0);
        if extra == 0 { self.cache.len() } else { self.cache.len() + usize::from(!self.cache.is_empty()) + extra }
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
        self.render_slice(width, theme, RenderSlice::Skip(0))
    }

    /// Render at most the last `max_lines` wrapped lines without cloning earlier prefix lines.
    pub fn render_last(&mut self, width: usize, theme: &Theme, max_lines: usize) -> Vec<Line> {
        self.render_slice(width, theme, RenderSlice::Last(max_lines))
    }

    fn render_open_fence(
        open: &mut OpenFence,
        text: &str,
        caches: (&[Line], &[Line]),
        width: usize,
        theme: &Theme,
        skip: usize,
    ) -> Vec<Line> {
        let (cache, cache_notes) = caches;
        open.scan_from = text.rfind('\n').map_or(open.header_end, |p| (p + 1).max(open.header_end));
        let body_raw = &text[open.header_end..];
        let code_text = body_raw.strip_suffix('\n').unwrap_or(body_raw);
        let avail = width.max(4);
        let (completed, tail_line) = open.highlight.update(code_text, &open.lang, theme, true);
        let total_lines = (completed.len() + usize::from(tail_line.is_some())).max(1);
        let nw = total_lines.to_string().len();
        // `completed_cards`: the rows of the first `completed_src` code lines (several if wrapped)
        if nw != open.nw || open.completed_src > completed.len() {
            (open.completed_cards, open.completed_src, open.nw) = (Vec::new(), 0, nw);
        }
        for (i, l) in completed.iter().enumerate().skip(open.completed_src) {
            open.completed_cards.extend(super::code::code_card_rows(l.spans.clone(), i, nw, avail, &open.card_style));
        }
        open.completed_src = completed.len();
        let tail =
            tail_line.map(|tl| (tl.spans, completed.len())).or(open.completed_cards.is_empty().then(|| (vec![], 0)));
        let tail_rows =
            tail.map_or_else(Vec::new, |(sp, i)| super::code::code_card_rows(sp, i, nw, avail, &open.card_style));
        let label = super::code::code_label(&open.lang, true, &open.card_style);
        let extra_label = super::code::top_label_row(avail, &label, &open.card_style);
        let has_extra_label = extra_label.is_some();
        let has_lead_blank = !cache.is_empty();
        let has_notes = !cache_notes.is_empty();
        let body_len = open.completed_cards.len() + tail_rows.len();
        let total = cache.len()
            + usize::from(has_lead_blank)
            + 1
            + usize::from(has_extra_label)
            + body_len
            + 1
            + if has_notes { 1 + cache_notes.len() } else { 0 };
        if skip >= total {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(total - skip);
        let mut pos = 0usize;
        if skip < cache.len() {
            out.extend(cache[skip..].iter().cloned());
        }
        pos += cache.len();
        fn push_one(out: &mut Vec<Line>, pos: &mut usize, skip: usize, line: Line) {
            if *pos >= skip {
                out.push(line);
            }
            *pos += 1;
        }
        if has_lead_blank {
            push_one(&mut out, &mut pos, skip, Line::empty());
        }
        push_one(
            &mut out,
            &mut pos,
            skip,
            super::code::code_edge_line(&open.card_style.top_glyph, avail, open.card_style.edge),
        );
        if let Some(extra) = extra_label {
            push_one(&mut out, &mut pos, skip, extra);
        }
        let start = skip.saturating_sub(pos);
        if start < open.completed_cards.len() {
            out.extend(open.completed_cards[start..].iter().cloned());
        }
        pos += open.completed_cards.len();
        for row in tail_rows {
            push_one(&mut out, &mut pos, skip, row);
        }
        push_one(
            &mut out,
            &mut pos,
            skip,
            super::code::code_edge_line(&open.card_style.bottom_glyph, avail, open.card_style.edge),
        );
        if has_notes {
            push_one(&mut out, &mut pos, skip, Line::empty());
            let start = skip.saturating_sub(pos);
            if start < cache_notes.len() {
                out.extend(cache_notes[start..].iter().cloned());
            }
        }
        out
    }

    /// The rendered rows from row `skip` on — what a streaming block still shows live once its
    /// first `skip` rows are in the scrollback. Only the source after the stable prefix is
    /// scanned and parsed, and only the rows asked for are copied.
    pub fn render_from(&mut self, width: usize, theme: &Theme, skip: usize) -> Vec<Line> {
        self.render_slice(width, theme, RenderSlice::Skip(skip))
    }

    fn render_slice(&mut self, width: usize, theme: &Theme, slice: RenderSlice) -> Vec<Line> {
        let visible_end = self.hold_cache.visible_end(&self.text, self.finished);
        let src_full = &self.text[..visible_end];
        if super::image::layout_pass_active() && mare_shared::markdown::has_images(src_full) {
            let all = render_markdown_with_doc_id(src_full, width, theme, self.link_doc_id);
            let skip = match slice {
                RenderSlice::Skip(s) => s,
                RenderSlice::Last(n) => all.len().saturating_sub(n),
            };
            return all.into_iter().skip(skip).collect();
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
            return collect_render_slice(&self.cache, false, &[], rest, slice);
        }
        if fresh
            && let Some(open) = self.open_fence.as_mut()
            && visible_end >= open.scan_from
        {
            let delta = &self.text[open.scan_from..visible_end];
            if !delta.contains('\r')
                && !delta.contains('\0')
                && !contains_closing_fence(delta, open.fence_char, open.fence_len)
            {
                return match slice {
                    RenderSlice::Skip(s) => Self::render_open_fence(
                        open,
                        &self.text[..visible_end],
                        (&self.cache, &self.cache_notes),
                        width,
                        theme,
                        s,
                    ),
                    RenderSlice::Last(n) => {
                        let all = Self::render_open_fence(
                            open,
                            &self.text[..visible_end],
                            (&self.cache, &self.cache_notes),
                            width,
                            theme,
                            0,
                        );
                        let skip = all.len().saturating_sub(n);
                        all.into_iter().skip(skip).collect()
                    }
                };
            }
            self.open_fence = None;
            self.highlight = Default::default();
        } else if !fresh {
            self.open_fence = None;
            self.highlight = Default::default();
            if self.open_para.take().is_some() || self.open_list.take().is_some() {
                self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
            }
        }
        if fresh
            && self.cache_notes.is_empty()
            && let Some(p) = self.open_para.as_mut()
            && visible_end >= p.scan_from
        {
            if !contains_para_hazard(&self.text[p.scan_from..visible_end]) {
                p.scan_from = tail_scan_from(&self.text[..visible_end], p.start, 1);
                if p.tail.is_none() {
                    let rem = &self.text[p.committed..visible_end];
                    let (mut tail_lines, tail_notes) =
                        render_parts_with_trim(rem, width, theme, self.link_doc_id, p.committed, p.strip_lead_space);
                    if tail_notes.is_empty() {
                        if rem.len() >= p.next_cut_at {
                            let cuts = collect_safe_para_cuts(rem);
                            let mut advanced = false;
                            for (cut, next_end) in cuts.into_iter().rev() {
                                if !safe_para_cut_tail(&rem[cut..]) {
                                    continue;
                                }
                                let (pref, _) = render_parts_with_trim(
                                    &rem[..cut - 1],
                                    width,
                                    theme,
                                    self.link_doc_id,
                                    p.committed,
                                    p.strip_lead_space,
                                );
                                let (with_next, _) = render_parts_with_trim(
                                    &rem[..next_end],
                                    width,
                                    theme,
                                    self.link_doc_id,
                                    p.committed,
                                    p.strip_lead_space,
                                );
                                let k = pref.len();
                                if k >= 1
                                    && with_next.len() == k + 1
                                    && with_next[..k - 1] == pref[..k - 1]
                                    && with_next[k - 1].plain().trim_end_matches(' ') == pref[k - 1].plain()
                                {
                                    let next_strip = rem[cut..].starts_with('`')
                                        && with_next[k].spans.first().is_some_and(|s| !s.text.starts_with(' '));
                                    if next_strip
                                        || with_next[k].spans.first().is_some_and(|s| !s.text.starts_with(' '))
                                    {
                                        let at = p.prefix.len();
                                        p.prefix.extend_from_slice(&with_next[..k]);
                                        if p.committed > p.start {
                                            p.prefix[at].soft_wrap = Some(PARA_CONT);
                                        }
                                        p.committed += cut;
                                        p.strip_lead_space = next_strip;
                                        p.next_cut_at = 1024;
                                        let (new_tail, _) = render_parts_with_trim(
                                            &self.text[p.committed..visible_end],
                                            width,
                                            theme,
                                            self.link_doc_id,
                                            p.committed,
                                            p.strip_lead_space,
                                        );
                                        tail_lines = new_tail;
                                        advanced = true;
                                        break;
                                    }
                                }
                            }
                            if !advanced {
                                p.next_cut_at = rem.len() + 256;
                            }
                        }
                        if let Some(first) = tail_lines.first_mut().filter(|_| p.committed > p.start) {
                            first.soft_wrap = Some(PARA_CONT);
                        }
                        p.tail = Some(tail_lines);
                    } else {
                        self.open_para = None;
                        self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
                    }
                }
                if let Some(p) = &self.open_para
                    && let Some(tail_lines) = &p.tail
                {
                    let lead = !self.cache.is_empty() && (!p.prefix.is_empty() || !tail_lines.is_empty());
                    return collect_render_slice(&self.cache, lead, &p.prefix, tail_lines, slice);
                }
            } else {
                self.open_para = None;
                self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
            }
        }
        if fresh
            && self.cache_notes.is_empty()
            && let Some(l) = self.open_list.as_mut()
            && visible_end >= l.scan_from
        {
            if !contains_list_hazard(&self.text[l.scan_from..visible_end], l.marker) {
                l.scan_from = tail_scan_from(&self.text[..visible_end], l.start, 2);
                if l.tail.is_none() {
                    let rem = &self.text[l.committed..visible_end];
                    let bytes = rem.as_bytes();
                    let mut cut = None;
                    for idx in (0..bytes.len()).rev() {
                        if bytes[idx] == b'\n'
                            && bytes.get(idx + 1) == Some(&l.marker)
                            && bytes.get(idx + 2) == Some(&b' ')
                            && bytes.get(idx + 3).is_some_and(|&c| !matches!(c, b'-' | b'*' | b'+' | b' ' | b'\n'))
                        {
                            cut = Some(idx);
                            break;
                        }
                    }
                    let mut ok_list = true;
                    if let Some(rel) = cut
                        && rel > 0
                    {
                        let (items, notes) = render_parts_with_link_ctx(
                            &self.text[l.committed..l.committed + rel + 1],
                            width,
                            theme,
                            None,
                            self.link_doc_id,
                            l.committed,
                        );
                        if notes.is_empty() && !items.is_empty() {
                            l.prefix.extend(items);
                            l.committed += rel + 1;
                        } else {
                            ok_list = false;
                        }
                    }
                    if ok_list {
                        let (tail_lines, tail_notes) = render_parts_with_link_ctx(
                            &self.text[l.committed..visible_end],
                            width,
                            theme,
                            None,
                            self.link_doc_id,
                            l.committed,
                        );
                        if tail_notes.is_empty() {
                            l.tail = Some(tail_lines);
                        } else {
                            self.open_list = None;
                            self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
                        }
                    } else {
                        self.open_list = None;
                        self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
                    }
                }
                if let Some(l) = &self.open_list
                    && let Some(tail_lines) = &l.tail
                {
                    let lead = !self.cache.is_empty() && (!l.prefix.is_empty() || !tail_lines.is_empty());
                    return collect_render_slice(&self.cache, lead, &l.prefix, tail_lines, slice);
                }
            } else {
                self.open_list = None;
                self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
            }
        }
        let from = if fresh { self.cache_src_len.min(visible_end) } else { 0 };
        let split = from + stable_split(&self.text[from..visible_end]);
        let waited = super::image::unsettled();
        if !fresh || split < self.cache_src_len {
            (self.cache, self.cache_notes) = if split == 0 {
                Default::default()
            } else {
                render_parts_with_link_ctx(&self.text[..split], width, theme, None, self.link_doc_id, 0)
            };
            self.cache_src_len = split;
            self.cache_width = width;
            self.cache_images = images;
            self.cache_theme = Some(theme.clone());
            self.cache_theme_gen = theme_gen;
            self.prefix_epoch = self.prefix_epoch.wrapping_add(1);
        } else if split > self.cache_src_len {
            // only the newly completed blocks are parsed; earlier blocks stay cached
            let (more, notes) = render_parts_with_link_ctx(
                &self.text[self.cache_src_len..split],
                width,
                theme,
                None,
                self.link_doc_id,
                self.cache_src_len,
            );
            join_blocks(&mut self.cache, more);
            join_blocks(&mut self.cache_notes, notes);
            self.cache_src_len = split;
            self.highlight = Default::default();
        }
        // a picture of the stable prefix is still being prepared: its placeholder is in the
        // cache — build it all again next time (it's only kept for this frame)
        if super::image::unsettled() != waited {
            self.cache_width = 0;
        }
        if self.cache_width == width
            && let Some((fc, flen, lang, rel_header_end)) = try_open_fence(&self.text[split..visible_end])
        {
            self.highlight = Default::default();
            let mut open = OpenFence {
                header_end: split + rel_header_end,
                scan_from: split + rel_header_end,
                fence_char: fc,
                fence_len: flen,
                lang,
                card_style: super::code::code_card_style(theme),
                nw: 0,
                completed_cards: Vec::new(),
                completed_src: 0,
                highlight: Default::default(),
            };
            let out = match slice {
                RenderSlice::Skip(s) => Self::render_open_fence(
                    &mut open,
                    &self.text[..visible_end],
                    (&self.cache, &self.cache_notes),
                    width,
                    theme,
                    s,
                ),
                RenderSlice::Last(n) => {
                    let all = Self::render_open_fence(
                        &mut open,
                        &self.text[..visible_end],
                        (&self.cache, &self.cache_notes),
                        width,
                        theme,
                        0,
                    );
                    let skip = all.len().saturating_sub(n);
                    all.into_iter().skip(skip).collect()
                }
            };
            self.open_fence = Some(open);
            return out;
        }
        if self.cache_width == width && self.cache_notes.is_empty() && visible_end.saturating_sub(split) >= 256 {
            let tail_src = &self.text[split..visible_end];
            if starts_plain_paragraph(tail_src) && !contains_para_hazard(tail_src) {
                let scan_from = tail_scan_from(&self.text[..visible_end], split, 1);
                self.open_para = Some(OpenParagraph {
                    start: split,
                    committed: split,
                    scan_from,
                    next_cut_at: 1024,
                    strip_lead_space: false,
                    prefix: Vec::new(),
                    tail: None,
                });
                return self.render_slice(width, theme, slice);
            }
            if let Some(marker) = try_open_list_marker(tail_src) {
                let scan_from = tail_scan_from(&self.text[..visible_end], split, 2);
                self.open_list = Some(OpenList {
                    start: split,
                    marker,
                    committed: split,
                    scan_from,
                    prefix: Vec::new(),
                    tail: None,
                });
                return self.render_slice(width, theme, slice);
            }
        }
        // footnotes stay after the growing tail: at the end of the answer
        let (tail, tail_notes) = render_parts_with_link_ctx(
            &self.text[split..visible_end],
            width,
            theme,
            Some(&mut self.highlight),
            self.link_doc_id,
            split,
        );
        let mut rest = tail;
        let mut notes = self.cache_notes.clone();
        join_blocks(&mut notes, tail_notes);
        join_blocks(&mut rest, notes);
        if !self.cache.is_empty() && !rest.is_empty() {
            rest.insert(0, Line::empty());
        }
        if super::image::unsettled() == waited {
            let frame = self.frame.insert(rest);
            collect_render_slice(&self.cache, false, &[], frame, slice)
        } else {
            self.frame = None;
            collect_render_slice(&self.cache, false, &[], &rest, slice)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_streaming_hold_len(src: &str) -> usize {
        if src.is_empty() {
            return 0;
        }
        let mut fence: Option<(char, usize)> = None;
        let mut para_start = 0usize;
        let mut offset = 0usize;
        for line in src.split_inclusive('\n') {
            let complete = line.ends_with('\n');
            let content = line.trim_end_matches(['\n', '\r']);
            let trimmed = content.trim_start();
            let indent = content.len() - trimmed.len();
            let mut toggled_fence = false;
            if indent < 4 {
                let fc = trimmed.chars().next();
                if let Some(c @ ('`' | '~')) = fc {
                    let n = trimmed.chars().take_while(|&x| x == c).count();
                    if n >= 3 {
                        match fence {
                            None if c == '~' || !trimmed[n..].contains('`') => {
                                fence = Some((c, n));
                                toggled_fence = true;
                            }
                            Some((fc, fnn)) if fc == c && n >= fnn && trimmed[n..].trim().is_empty() => {
                                fence = None;
                                para_start = offset + line.len();
                                toggled_fence = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !toggled_fence && fence.is_none() && complete && trimmed.is_empty() {
                para_start = offset + line.len();
            }
            offset += line.len();
        }
        if fence.is_some() {
            return src.len();
        }
        let mut visible_end = src.len();
        let tail_slice = &src[para_start..];
        let bytes = tail_slice.as_bytes();
        let mut i = 0usize;
        let mut open_bt: Option<(usize, usize)> = None;
        while i < bytes.len() {
            if bytes[i] == b'\\' && open_bt.is_none() && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'`' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let run = i - start;
                match open_bt {
                    None => open_bt = Some((start, run)),
                    Some((_, open_run)) if open_run == run => open_bt = None,
                    Some(_) => {}
                }
                continue;
            }
            i += 1;
        }
        if let Some((rel_bt, run)) = open_bt {
            let line_start = tail_slice[..rel_bt].rfind('\n').map_or(0, |p| p + 1);
            let prefix = &tail_slice[line_start..rel_bt];
            let at_line_start = prefix.len() <= 3 && prefix.bytes().all(|b| b == b' ');
            let only_leading_fence_prefix = at_line_start && run < 3 && rel_bt + run == tail_slice.len();
            if !only_leading_fence_prefix {
                visible_end = para_start + rel_bt;
            }
        }
        if visible_end > para_start {
            let block = &src[para_start..visible_end];
            let mut lines: Vec<(usize, &str)> = Vec::new();
            let mut pos = 0usize;
            for l in block.split_inclusive('\n') {
                lines.push((pos, l));
                pos += l.len();
            }
            if !lines.is_empty() {
                let l0_trim = lines[0].1.trim_end_matches(['\n', '\r']).trim_start();
                if lines.len() == 1 {
                    if l0_trim.starts_with('|') {
                        return para_start + lines[0].0;
                    }
                } else if lines.len() == 2 && !lines[1].1.ends_with('\n') {
                    let l1_trim = lines[1].1.trim_start();
                    if l0_trim.contains('|') && is_delim_prefix(l1_trim) {
                        return para_start + lines[0].0;
                    }
                } else if lines.len() >= 3
                    && lines[0].1.contains('|')
                    && lines[1].1.ends_with('\n')
                    && is_valid_table_delim(lines[1].1)
                {
                    let (last_rel, last_line) = *lines.last().unwrap();
                    if !last_line.ends_with('\n') && last_line.trim_start().starts_with('|') {
                        return para_start + last_rel;
                    }
                }
            }
        }
        visible_end
    }

    #[test]
    fn incremental_hold_cache_matches_full_rescan_at_every_boundary() {
        let samples = [
            "plain \\`escaped` and ``double `inner` `` end\r\n\r\n```rust\nlet x = `a`;\n``` not closed\n```\n\n| A | B |\n| --- | :---: |\n| 1 | 2 |\n| 3 | 4\n",
            "```rs`not_fence`\n`unclosed``still_open`\n\n~~~py\nprint('ok')\n~~~\n| h1 | h2 |\n| --",
            "日本語 `コード` と \\`エスケープ` のテスト\n\n| 列1 | 列2 |\n| --- | --- |\n| 値 | 途中",
        ];
        for sample in samples {
            let mut cache = HoldScanCache::default();
            let mut buf = String::new();
            for ch in sample.chars() {
                buf.push(ch);
                let got = cache.visible_end(&buf, false);
                let expected = reference_streaming_hold_len(&buf);
                assert_eq!(got, expected, "mismatch at prefix {buf:?}");
                // Repeated unchanged call hits cache.
                assert_eq!(cache.visible_end(&buf, false), expected);
            }
            assert_eq!(cache.visible_end(&buf, true), buf.len());
        }
    }

    #[test]
    fn streaming_markdown_caches_hold_and_avoids_quadratic_rescan() {
        let theme = Theme::default();

        // 1. Multi-paragraph + fenced code + single long paragraph: verify linear total scan work.
        let mut sm = StreamingMarkdown::new();
        let mut expected = String::new();
        for i in 0..300 {
            let chunk = if i == 100 {
                "```rust\nfn fenced() {\n".to_string()
            } else if i == 160 {
                "}\n```\n\n".to_string()
            } else if i > 100 && i < 160 {
                format!("    let v{i} = \"`line {i}`\";\n")
            } else if i > 200 {
                // Single long paragraph without blank lines (exercises incremental inline scan).
                format!("word{i} with `code_{i}` and plain text ")
            } else {
                format!("paragraph {i} with `span_{i}`.\n\n")
            };
            expected.push_str(&chunk);
            sm.push(&chunk);
            let rendered_a = sm.render(80, &theme);
            let rendered_b = sm.render(80, &theme);
            assert_eq!(rendered_a, rendered_b, "unchanged render must hit cache identically at step {i}");
        }
        let total = expected.len();
        assert!(
            sm.hold_cache.cache_hits >= 300,
            "unchanged renders must hit hold_cache ({} hits)",
            sm.hold_cache.cache_hits
        );
        assert!(
            sm.hold_cache.fence_scan_bytes <= total * 3,
            "fence scan must stay linear: scanned {} bytes for {total}-byte stream",
            sm.hold_cache.fence_scan_bytes
        );
        assert!(
            sm.hold_cache.inline_scan_bytes <= total * 3,
            "inline scan must stay linear: scanned {} bytes for {total}-byte stream",
            sm.hold_cache.inline_scan_bytes
        );

        let mut fresh = StreamingMarkdown::new();
        fresh.set_text(&expected);
        assert_eq!(sm.render(80, &theme), fresh.render(80, &theme));
        sm.set_finished(true);
        fresh.set_finished(true);
        assert_eq!(sm.render(80, &theme), fresh.render(80, &theme));
    }
}
