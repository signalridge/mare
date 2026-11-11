//! Select popup filtering and heading skipping.

use crate::app::*;

/// The nearest selectable (non-heading) position from `at` in `visible`, searching down (or up)
/// first, then the other way; `at` itself when nothing is selectable.
pub(crate) fn skip_headers(items: &[SelectItem], visible: &[usize], at: usize, down: bool) -> usize {
    let ok = |p: usize| visible.get(p).is_some_and(|&i| !items[i].header);
    if ok(at) || visible.is_empty() {
        return at;
    }
    let fwd = (at..visible.len()).find(|&p| ok(p));
    let back = (0..at.min(visible.len())).rev().find(|&p| ok(p));
    if down { fwd.or(back) } else { back.or(fwd) }.unwrap_or(at)
}

/// Popup filtering: fuzzy (nucleo, like fzf) over label + detail, best matches first; ties keep
/// the original order. Friendly model names live in `detail`, so they match too (SPEC §6.8).
/// Rows matching the search text. Fuzzy by default; `re:<regex>` is a case-insensitive regular
/// expression and `"exact phrase"` a case-insensitive substring (SPEC §5.3.2, the /resume and
/// /tree searches). Group headings only show without a search.
pub(crate) fn filter_items(items: &[SelectItem], filter: &str) -> Vec<usize> {
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
    use nucleo_matcher::{Config, Matcher, Utf32Str};
    if filter.trim().is_empty() {
        return (0..items.len()).collect();
    }
    let hay = |it: &SelectItem| match &it.detail {
        Some(d) => format!("{} {d}", it.label),
        None => it.label.clone(),
    };
    if let Some(re) = filter.strip_prefix("re:") {
        // an unfinished pattern (`re:foo(`) matches nothing rather than everything
        let Ok(re) = regex::RegexBuilder::new(re).case_insensitive(true).build() else { return vec![] };
        return items
            .iter()
            .enumerate()
            .filter(|(_, it)| !it.header && re.is_match(&hay(it)))
            .map(|(i, _)| i)
            .collect();
    }
    if let Some(q) = filter.strip_prefix('"') {
        let q = q.strip_suffix('"').unwrap_or(q).to_lowercase();
        return items
            .iter()
            .enumerate()
            .filter(|(_, it)| !it.header && hay(it).to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect();
    }
    let pat = Pattern::parse(filter, CaseMatching::Smart, Normalization::Smart);
    let mut m = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| !it.header)
        .filter_map(|(i, it)| {
            let hay = hay(it);
            pat.score(Utf32Str::new(&hay, &mut buf), &mut m).map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}
