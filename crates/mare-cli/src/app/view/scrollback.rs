//! Scrollback commits: `ui/commit:before` holds, replay after a resize.

use crate::app::*;

/// Lines waiting for `ui/commit:before` before they go into scrollback (shown in the live area
/// meanwhile, committed in order).
pub(in crate::app) struct HeldCommit {
    id: u64,
    pub(super) lines: Vec<Line>,
    ready: Option<Vec<Line>>,
}

impl App {
    /// Commits pass `ui/commit:before` listeners (if any) before they reach scrollback.
    pub(super) fn route_commit(&mut self, commit: Vec<Line>) -> Vec<Line> {
        if !commit.is_empty() {
            let hooked = self.host.kernel.listener_count("ui/commit:before") > 0;
            if hooked || !self.held.is_empty() {
                self.held_seq += 1;
                let id = self.held_seq;
                let ready = if hooked { None } else { Some(commit.clone()) };
                if hooked {
                    let texts: Vec<String> = commit.iter().map(Line::plain).collect();
                    let (h, tx) = (self.host.clone(), self.app_tx.clone());
                    tokio::task::spawn_local(async move {
                        let run = async {
                            let lua = h.lua();
                            let v = mare_shared::lua::json_to_lua(lua, &serde_json::json!({ "lines": texts })).ok()?;
                            let out = h.kernel.waterfall("ui/commit:before", v, mlua::MultiValue::new()).await;
                            let j = mare_shared::lua::lua_to_json(lua, out).ok()?;
                            let lines = j.get("lines")?.as_array()?;
                            Some(lines.iter().map(|l| l.as_str().unwrap_or_default().to_string()).collect::<Vec<_>>())
                        };
                        // a stuck listener can't hold scrollback hostage: originals after 2s
                        let lines = tokio::time::timeout(Duration::from_secs(2), run).await.ok().flatten();
                        let _ = tx.send(AppMsg::CommitReady(id, lines));
                    });
                }
                self.held.push_back(HeldCommit { id, lines: commit, ready });
            } else {
                self.after_commit(&commit);
                return commit;
            }
        }
        let mut out = vec![];
        while self.held.front().is_some_and(|h| h.ready.is_some()) {
            out.extend(self.held.pop_front().and_then(|h| h.ready).unwrap_or_default());
        }
        if !out.is_empty() {
            self.after_commit(&out);
        }
        out
    }

    /// `ui/commit:before` answered: unchanged lines keep their styles, rewritten or added ones
    /// are untrusted text (SGR colors parsed, every other escape removed).
    pub(in crate::app) fn commit_ready(&mut self, id: u64, lines: Option<Vec<String>>) {
        let Some(h) = self.held.iter_mut().find(|h| h.id == id) else { return };
        h.ready = Some(match lines {
            None => h.lines.clone(),
            Some(texts) => texts
                .iter()
                .enumerate()
                .map(|(i, t)| match h.lines.get(i) {
                    Some(l) if l.plain() == *t => l.clone(),
                    _ => mare_shared::ansi::sgr_line(&mare_shared::ansi::sanitize(t, true), Style::default()),
                })
                .collect(),
        });
    }

    fn after_commit(&self, lines: &[Line]) {
        if self.host.kernel.listener_count("ui/commit:after") > 0 {
            let texts: Vec<String> = lines.iter().map(Line::plain).collect();
            self.emit("ui/commit:after", serde_json::json!({ "lines": texts }));
        }
    }

    /// Everything still held, in order (exit: nothing may be lost).
    pub(in crate::app) fn drain_held(&mut self) -> Vec<Line> {
        self.held.drain(..).flat_map(|h| h.ready.unwrap_or(h.lines)).collect()
    }

    /// Resize reflow (SPEC §6.4.1, Codex): re-render committed history at the current width from
    /// the in-memory records, clear the terminal's scrollback and screen, and replay all of it
    /// (up to the terminal's row cap). A streaming block's committed part is recomputed from its
    /// committed *source position*, not the old row count.
    pub(in crate::app) fn rebuild_history(&mut self) {
        // the scrollback can't be redrawn: its pictures are waited for, not reserved
        let _images = mare_tui::image::blocking();
        let theme = self.theme();
        let w = self.width.max(10);
        if self.committed < self.blocks.len() {
            let b = &mut self.blocks[self.committed];
            if b.partial > 0
                && let Some(md) = b.md.as_mut()
            {
                let src = b.sc.drained_src.min(md.text().len());
                let n = md.rows_for(src, w.saturating_sub(2), &theme);
                md.drop_cache();
                b.sc.rewidth(n);
                b.partial = n;
            }
        }
        let cap = self.reflow_cap;
        let mut rows: Vec<Line> = vec![];
        if self.committed < self.blocks.len() && self.blocks[self.committed].partial > 0 {
            let idx = self.committed;
            let p = self.blocks[idx].partial;
            rows = self.blocks[idx].render(w, &theme, 0, false);
            rows.truncate(p);
            if idx > 0 {
                rows.insert(0, Line::empty());
            }
        }
        for idx in (0..self.committed).rev() {
            if rows.len() >= cap {
                break;
            }
            // Historical image payloads are materialized only for the current visible tail.
            // Ctrl+T has its own observable viewport for older rows.
            let measured = {
                let _measure = mare_tui::image::measure_only();
                self.blocks[idx].render(w, &theme, 0, self.expand_all)
            };
            let mut r = if rows.len() < self.height {
                let _window =
                    mare_tui::image::window(measured.len().saturating_sub(self.height - rows.len()), measured.len());
                self.blocks[idx].render(w, &theme, 0, self.expand_all)
            } else {
                measured
            };
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
            if idx > 0 {
                r.insert(0, Line::empty());
            }
            r.append(&mut rows);
            rows = r;
        }
        if rows.len() > cap {
            rows.drain(..rows.len() - cap);
        }
        let bytes = self.renderer.replay_bytes(&rows);
        mare_tui::out::write(bytes);
        self.emit("ui/reflow", serde_json::json!({ "rows": rows.len() }));
    }
}
