//! Overlay placement over drawn rows: notification cards (`overlay_notices`) and centred popups
//! (`overlay_popup`), shared by the live area, fullscreen and the transcript overlay.

use super::notices::icon_for;
use crate::app::*;

impl App {
    /// Notification cards at the right of the live area (or transcript), newest at the top (Yazi notify).
    /// With a popup, completion, or above-editor banner open, cards sit above it without covering it;
    /// deferred cards wait without expiring until room returns.
    pub(super) fn overlay_notices(
        &mut self,
        live: &mut Vec<Line>,
        target: NoticeTarget,
        w: usize,
        theme: &Theme,
        _set: frame::BorderSet,
        cursor: &mut Option<(usize, usize)>,
    ) -> usize {
        if self.notices.is_empty() {
            return 0;
        }
        let layout = match &target {
            NoticeTarget::Live(l) => Some(l),
            NoticeTarget::Transcript { safe_top, safe_bottom } => {
                if self.modal.is_some() || *safe_bottom <= *safe_top + 1 {
                    self.notices.defer(mare_tui::render::clock_now());
                    return 0;
                }
                None
            }
        };
        let protected_top = |l: &NoticeLayout| {
            l.pop_top
                .unwrap_or(l.editor_top)
                .min(l.working_row.unwrap_or(usize::MAX))
                .min(l.above_editor_top.unwrap_or(usize::MAX))
                .min(l.completion_top.unwrap_or(usize::MAX))
                .min(l.editor_top)
        };
        let max_above = layout.map(|l| protected_top(l) + l.max_h.saturating_sub(live.len()));
        let budget = match &target {
            NoticeTarget::Live(l) => l.pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(l.max_h))),
            NoticeTarget::Transcript { safe_top, safe_bottom } => Some(safe_bottom.saturating_sub(safe_top + 1)),
        };
        let half_cap = layout.map(|l| l.max_h / 2);
        let covering_budget = layout.and_then(|l| (l.stream_end > 0).then(|| l.max_h.saturating_sub(live.len())));
        let mut covering = false;
        let mut visible_cards = 0;
        let cw = (w / 2).clamp(24, 44).min(w).max(6);
        let mut cards: Vec<(usize, Line)> = vec![];
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        for (text, level, _) in self.notices.iter().rev() {
            let is_first = self.notices.is_first_card(text);
            let (style, icon_key) = alert_style_keys(level);
            let name = match level.as_str() {
                "error" => tx.tr("Error"),
                "warning" | "warn" => tx.tr("Warning"),
                "success" => tx.tr("Done"),
                _ => tx.tr("Info"),
            };
            let icon = icon_for(theme, icon_key);
            let (card_w, mut max_rows) = box_fit_metrics(text, is_first, w, cw);
            // When space above the editor/working line is tight (e.g. narrow 24x10 terminals),
            // clip the newest card's body rows to fit the available height instead of suppressing it.
            if layout.is_some() && cards.is_empty() {
                let covers_est = w.saturating_sub(card_w) < w / 2;
                let mut cap = usize::MAX;
                if let Some(b) = budget {
                    cap = cap.min(b);
                }
                if let Some(b) = max_above {
                    cap = cap.min(b);
                }
                if covers_est && let Some(b) = covering_budget {
                    cap = cap.min(b);
                }
                if cap >= 3 {
                    max_rows = max_rows.min(cap - 2);
                }
            }
            let mut card = self
                .notice_card_lines(text, level, icon, &name, style, is_first, card_w, max_rows, theme, STATIC_FRAME)
                .unwrap_or_else(|| {
                    build_notice_card(text, theme, (style, &name, icon), (card_w, max_rows), &self.ui.i18n)
                });
            let max_w = card_w.min(w);
            for line in &mut card {
                if line.width() > max_w {
                    *line = truncate_line(line, max_w);
                }
            }
            let actual_w = card.iter().map(Line::width).max().unwrap_or(0).min(w);
            let x = w.saturating_sub(actual_w);
            let covers = x < w / 2;
            let next_len = cards.len() + card.len();
            if budget.is_some_and(|b| next_len > b)
                || max_above.is_some_and(|b| next_len > b)
                || (!cards.is_empty() && half_cap.is_some_and(|b| next_len > b))
                || covers && covering_budget.is_some_and(|b| next_len > b)
            {
                break;
            }
            visible_cards += 1;
            covering |= covers;
            cards.extend(card.into_iter().map(|l| (x, l)));
        }
        let mut extra = 0;
        let start_row = match target {
            NoticeTarget::Live(layout) => {
                let room = if covering && layout.stream_end > 0 { 0 } else { protected_top(&layout) };
                if room < cards.len() {
                    extra = (cards.len() - room).min(layout.max_h.saturating_sub(live.len()));
                    for _ in 0..extra {
                        live.insert(0, Line::empty());
                    }
                    *cursor = cursor.map(|(r, c)| (r + extra, c));
                }
                0
            }
            NoticeTarget::Transcript { safe_top, safe_bottom } => {
                let min_x = cards.iter().map(|(x, _)| *x).min().unwrap_or(w);
                let bottom_slot = safe_bottom.checked_sub(cards.len()).filter(|&start| {
                    start >= safe_top && live[start..safe_bottom].iter().all(|l| !line_has_ink_from(l, min_x))
                });
                bottom_slot.unwrap_or(safe_top)
            }
        };
        for (i, (x, c)) in cards.iter().take(live.len().saturating_sub(start_row)).enumerate() {
            let row = start_row + i;
            if live[row].width() > w {
                live[row] = slice_cells(&live[row], 0, w);
            }
            live[row] = overlay_line(&live[row], *x, c);
        }
        self.notices
            .set_visible_count(if self.modal.is_some() { 0 } else { visible_cards }, mare_tui::render::clock_now());
        extra
    }
}

pub(super) enum NoticeTarget {
    Live(NoticeLayout),
    Transcript { safe_top: usize, safe_bottom: usize },
}

pub(super) struct NoticeLayout {
    pub(super) stream_end: usize,
    pub(super) pop_top: Option<usize>,
    pub(super) working_row: Option<usize>,
    pub(super) above_editor_top: Option<usize>,
    pub(super) completion_top: Option<usize>,
    pub(super) editor_top: usize,
    pub(super) max_h: usize,
}

fn line_has_ink_from(line: &Line, start_col: usize) -> bool {
    let w = line.width();
    w > start_col && slice_cells(line, start_col, w).spans.iter().any(|sp| !sp.text.trim().is_empty())
}

pub(super) struct OverlayBounds {
    pub(super) w: usize,
    pub(super) max_h: usize,
    pub(super) clear_row: bool,
}

pub(super) fn overlay_popup(
    live: &mut Vec<Line>,
    boxed: &[Line],
    pop_cursor: Option<(usize, usize)>,
    editor_top: &mut usize,
    cursor: &mut Option<(usize, usize)>,
    bounds: OverlayBounds,
) -> Option<usize> {
    if boxed.is_empty() {
        return None;
    }
    let OverlayBounds { w, max_h, clear_row } = bounds;
    let bw = boxed.iter().map(Line::width).max().unwrap_or(0);
    // Reserve space above the editor when the terminal has room (`<= max_h`), so modals sit
    // above the editor without covering it; on tiny terminals, float without exceeding `max_h`.
    if *editor_top < boxed.len() {
        let needed = boxed.len() - *editor_top;
        let extra = needed.min(max_h.saturating_sub(live.len()));
        for _ in 0..extra {
            live.insert(*editor_top, Line::empty());
        }
        *editor_top += extra;
        *cursor = cursor.map(|(r, c)| (r + extra, c));
    }
    let top = editor_top.saturating_sub(boxed.len()).min(live.len().saturating_sub(boxed.len()));
    let x = (w.saturating_sub(bw)) / 2;
    let empty = Line::empty();
    for (i, b) in boxed.iter().take(live.len().saturating_sub(top)).enumerate() {
        let base = if clear_row { &empty } else { &live[top + i] };
        live[top + i] = overlay_line(base, x, b);
    }
    if let Some((cr, cc)) = pop_cursor {
        *cursor = Some((top + 1 + cr, x + 2 + cc));
    }
    Some(top)
}

fn alert_style_keys(level: &str) -> (&'static str, &'static str) {
    match level {
        "error" => ("MareNotifyError", "error"),
        "warning" | "warn" => ("MareNotifyWarn", "warn"),
        _ => ("MareNotifyInfo", "info"),
    }
}

fn box_fit_metrics(text: &str, is_first: bool, w: usize, cw: usize) -> (usize, usize) {
    let cw = cw.max(6);
    if !(is_first && text.contains('\n')) {
        return (cw, 5);
    }
    let body_at = |cw: usize| {
        let inner = cw.saturating_sub(4).max(1);
        let mut body = vec![];
        for part in text.lines().take(5) {
            body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
        }
        body
    };
    let line_count = text.lines().count().clamp(1, 5);
    let first = text.lines().next().unwrap_or_default();
    let max_rows =
        wrap_line(&Line::raw(expand_tabs(first)), cw.saturating_sub(4).max(1)).len().max(line_count).clamp(1, 5);
    let mut card_w = cw;
    let mut body = body_at(cw);
    while body.len() > max_rows && card_w < w {
        card_w = (card_w + 4).min(w);
        body = body_at(card_w);
    }
    (card_w, max_rows.max(body.len()).clamp(1, 5))
}

fn build_notice_card(
    text: &str,
    theme: &Theme,
    (style, name, icon): (&str, &str, &str),
    (card_w, max_rows): (usize, usize),
    i18n: &mare_shared::i18n::Store,
) -> Vec<Line> {
    let set = frame::BorderSet::for_theme(&theme.border, &theme.icons);
    let vw = str_width(set.v);
    let inner = card_w.saturating_sub(vw * 2 + 2).max(1);
    let clean = sanitize(text);
    let mut body = vec![];
    for part in clean.split('\n') {
        body.extend(wrap_line(&Line::raw(expand_tabs(part)), inner));
    }
    if body.len() > max_rows {
        let tx = i18n.bind(mare_shared::i18n::CORE_NS);
        let shown = max_rows.saturating_sub(1);
        let omitted = body.len() - shown;
        body.truncate(shown);
        body.push(Line::styled(
            tx.trf("↓ {count} more lines", &[("count", &omitted.to_string())]),
            theme.fg("MareDim"),
        ));
    }
    let fb = mare_tui::fallback::Fallback::frame(
        vec![Span::styled(format!("{icon} {name}"), theme.style(style))],
        style,
        vec![mare_tui::fallback::Fallback::lines(body)],
    );
    mare_tui::fallback::render(&fb, card_w, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_notice_reports_the_number_of_clipped_lines() {
        let text = (1..=8).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let lines = build_notice_card(
            &text,
            &Theme::default(),
            ("MareNotifyInfo", "Info", "i"),
            (40, 3),
            &mare_shared::i18n::Store::default(),
        );
        let rendered = lines.iter().map(Line::plain).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("line 1") && rendered.contains("line 2"), "{rendered}");
        assert!(rendered.contains("↓ 6 more lines"), "{rendered}");
    }

    #[test]
    fn fallback_notice_keeps_every_row_within_box_borders() {
        let theme = Theme::default();
        let samples = [
            "Retrying (1) in 0.5s: stream ended before response.completed",
            "https://api.example.com/v1/responses/very-long-unbreakable-path-segment-that-exceeds-card-width",
            "\x1b[31mred\x1b[0m\t中文宽字符测试超长提示信息不断行边界检查",
            "short",
        ];
        for w in [16usize, 44, 110] {
            let cw = (w / 2).clamp(24, 44).min(w);
            for text in samples {
                let (card_w, max_rows) = box_fit_metrics(text, false, w, cw);
                let lines = build_notice_card(
                    text,
                    &theme,
                    ("MareNotifyWarn", "Warning", "⚠"),
                    (card_w, max_rows),
                    &mare_shared::i18n::Store::default(),
                );
                assert!(lines.len() >= 3, "box needs top/body/bottom for {text:?} at w={w}");
                for (idx, line) in lines.iter().enumerate() {
                    let plain = line.plain();
                    assert_eq!(
                        line.width(),
                        card_w,
                        "row {idx} width {} != card_w {card_w} (w={w}) for {text:?}:\n{plain}",
                        line.width()
                    );
                    if idx > 0 && idx + 1 < lines.len() {
                        assert!(
                            plain.starts_with('│') && plain.ends_with('│'),
                            "body row {idx} lost borders for {text:?}:\n{plain}"
                        );
                    }
                }
            }
        }
    }
}
