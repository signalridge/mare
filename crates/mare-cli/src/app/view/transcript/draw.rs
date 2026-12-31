//! Drawing the transcript overlay: the visible rows, pictures in view, the search row, a modal or
//! which-key box over the bottom, notice cards, diffed against the last frame.

use super::search::{search_anchor, step_active};
use crate::app::*;

impl App {
    pub(in crate::app::view) fn render_transcript(&mut self) {
        self.keymap.sync_from(&self.ui.keymap.read().unwrap());
        self.sync_component_locale();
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
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let status = self.transcript.search.as_ref().map(|se| {
            let text = if se.typing {
                format!("/{}", se.query)
            } else if se.matches.is_empty() {
                tx.trf("/{query}  no matches", &[("query", &se.query)])
            } else {
                // with none active, the match `n` lands on
                let i = se.active.unwrap_or_else(|| {
                    step_active(&se.matches, None, search_anchor(top, body_rows), false).unwrap_or(0)
                });
                tx.trf(
                    "/{query}  {index} of {total}  n/N next/previous, Esc clears",
                    &[("query", &se.query), ("index", &(i + 1).to_string()), ("total", &se.matches.len().to_string())],
                )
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
                let anim = self.blocks[block].has_animation(Expand::All, self.show_reasoning);
                visible_anim |= anim;
                if self.blocks[block].has_images(Expand::All, self.show_reasoning) || (block < committed && anim) {
                    let _window =
                        mare_tui::image::window(top.saturating_sub(start), (top + body_rows).saturating_sub(start));
                    let actual = self.blocks[block].render(
                        width,
                        &theme,
                        frame,
                        Expand::All,
                        self.show_reasoning,
                        None,
                        &self.ui.i18n,
                    );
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
            let bounds = super::super::overlay::NoticeTarget::Transcript {
                safe_top: hdr_len.max(1),
                safe_bottom: screen.len().saturating_sub(btm_len + search_rows),
            };
            self.overlay_notices(&mut screen, bounds, self.width, &theme, set, &mut no_cursor);
        }
        let frame: Vec<String> = screen.iter().map(|l| line_to_ansi(l, self.width, color)).collect();
        let (mut s, full) =
            super::super::alt_diff::diff(&self.transcript.frame, self.transcript.frame_width, &frame, self.width);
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
