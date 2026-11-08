//! Interactive TUI frontend. Owns the terminal, the transcript blocks, widgets, status bar,
//! editor and modals; plugins drive it through `mare.ui` commands.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, terminal};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};

use mare_host::{Host, HostOptions};
use mare_shared::style::*;
use mare_shared::ui::{BlockPatch, Node, SelectItem, UiCmd, UiShared};
use mare_tui::editor::{Editor, EditorAction, EditorRenderOpts};
use mare_tui::keys::key_to_string;
use mare_tui::markdown::StreamingMarkdown;
use mare_tui::render::{SPINNER, render_node};
use mare_tui::term::Renderer;

struct Block {
    id: u64,
    kind: String,
    node: Option<Node>,
    md: Option<StreamingMarkdown>,
    expanded: Option<Node>,
    finished: bool,
    /// lines already committed to scrollback while still streaming (long answers)
    partial: usize,
}

impl Block {
    fn apply(&mut self, p: BlockPatch) {
        if let Some(k) = p.kind {
            self.kind = k;
        }
        if let Some(n) = p.node {
            self.node = Some(n);
        }
        if let Some(e) = p.expanded {
            self.expanded = Some(e);
        }
        if let Some(m) = p.markdown {
            let mut sm = StreamingMarkdown::new();
            sm.set_text(&m);
            self.md = Some(sm);
        }
        if let Some(a) = p.append {
            self.md.get_or_insert_with(StreamingMarkdown::new).push(&a);
        }
    }

    fn render(&mut self, width: usize, theme: &Theme, frame: usize, expanded: bool) -> Vec<Line> {
        if expanded && let Some(e) = &self.expanded {
            return render_node(e, width, theme, frame);
        }
        if let Some(n) = &self.node {
            return render_node(n, width, theme, frame);
        }
        let Some(md) = self.md.as_mut() else { return vec![] };
        match self.kind.as_str() {
            "thinking" => {
                let inner = md.render(width.saturating_sub(2), theme);
                let style = theme.fg("MareThinking");
                let mut lines: Vec<Line> = inner.into_iter().map(|l| l.base_style(style)).collect();
                if !expanded && lines.len() > 6 {
                    lines = lines.split_off(lines.len() - 6);
                }
                prefix_lines(lines, Span::styled("✻ ", theme.fg("MareThinking")), Span::raw("  "))
            }
            _ => {
                let inner = md.render(width.saturating_sub(2), theme);
                prefix_lines(inner, Span::styled("● ", theme.fg("MareAssistantMarker")), Span::raw("  "))
            }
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

enum Modal {
    Select {
        title: String,
        items: Vec<SelectItem>,
        filter: String,
        selected: usize,
        reply: Option<oneshot::Sender<Option<usize>>>,
    },
    Input {
        title: String,
        editor: Editor,
        secret: bool,
        placeholder: String,
        reply: Option<oneshot::Sender<Option<String>>>,
    },
    Info {
        title: String,
        node: Node,
        scroll: usize,
    },
}

struct Completion {
    items: Vec<(String, String, Option<String>)>, // label, insert, detail
    selected: usize,
}

enum AppMsg {
    Completions(u64, Vec<(String, String, Option<String>)>),
}

struct App {
    host: Arc<Host>,
    ui: Arc<UiShared>,
    blocks: Vec<Block>,
    committed: usize,
    widgets: BTreeMap<(String, i64, String), Node>,
    status: BTreeMap<(String, i64, String), Node>,
    working: Option<(String, Option<String>, Instant)>,
    notice: Option<(String, String, Instant)>,
    editor: Editor,
    hint: Option<String>,
    modal: Option<Modal>,
    completion: Option<Completion>,
    completion_seq: u64,
    keymap: HashMap<String, String>,
    history: Vec<String>,
    hist_idx: Option<usize>,
    draft: String,
    renderer: Renderer,
    frame: usize,
    width: usize,
    height: usize,
    quit_armed: Option<Instant>,
    quit: bool,
    /// Ctrl+T transcript open (top line index)
    transcript: Option<usize>,
    editor_prompt: String,
    editor_placeholder: Option<String>,
    editor_busy_placeholder: Option<String>,
    editor_border: Option<String>,
    /// image attachments for the next message: (label, image block)
    attachments: Vec<(String, serde_json::Value)>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
}

fn history_path() -> std::path::PathBuf {
    mare_shared::paths::state_dir().join("history.jsonl")
}

fn load_history() -> Vec<String> {
    std::fs::read_to_string(history_path())
        .map(|s| s.lines().filter_map(|l| serde_json::from_str::<String>(l).ok()).collect())
        .unwrap_or_default()
}

fn append_history(s: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(history_path()) {
        let _ = writeln!(f, "{}", serde_json::to_string(s).unwrap_or_default());
    }
}

impl App {
    fn theme(&self) -> Theme {
        self.ui.theme.read().unwrap().clone()
    }

    fn animating(&self) -> bool {
        self.working.is_some()
            || self.blocks[self.committed..].iter().any(|b| matches!(&b.node, Some(n) if node_has_spinner(n)))
    }

    // --------------------------------------------------------------
    // UI commands from plugins
    // --------------------------------------------------------------
    fn handle_cmd(&mut self, cmd: UiCmd) {
        match cmd {
            UiCmd::BlockPush { id, kind, patch } => {
                let mut b = Block { id, kind, node: None, md: None, expanded: None, finished: false, partial: 0 };
                b.apply(patch);
                self.blocks.push(b);
            }
            UiCmd::BlockUpdate { id, patch } => {
                if let Some(b) = self.blocks.iter_mut().rev().find(|b| b.id == id) {
                    b.apply(patch);
                }
            }
            UiCmd::BlockFinish { id } => {
                if let Some(b) = self.blocks.iter_mut().rev().find(|b| b.id == id) {
                    b.finished = true;
                }
            }
            UiCmd::BlockRemove { id } => {
                if let Some(pos) = self.blocks.iter().position(|b| b.id == id)
                    && pos >= self.committed
                {
                    self.blocks.remove(pos);
                }
            }
            UiCmd::Print { node } => {
                let id = self.ui.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.blocks.push(Block {
                    id,
                    kind: "print".into(),
                    node: Some(node),
                    md: None,
                    expanded: None,
                    finished: true,
                    partial: 0,
                });
            }
            UiCmd::Widget { id, slot, order, node } => {
                self.widgets.retain(|k, _| k.2 != id);
                if let Some(n) = node {
                    self.widgets.insert((slot, order, id), n);
                }
            }
            UiCmd::Status { id, align, order, node } => {
                self.status.retain(|k, _| k.2 != id);
                if let Some(n) = node {
                    self.status.insert((align, order, id), n);
                }
            }
            UiCmd::Working { label, detail } => match label {
                Some(l) => {
                    let started = self.working.as_ref().map(|w| w.2).unwrap_or_else(Instant::now);
                    self.working = Some((l, detail, started));
                }
                None => self.working = None,
            },
            UiCmd::Notify { text, level } => self.notice = Some((text, level, Instant::now())),
            UiCmd::Select { title, items, selected, reply } => {
                self.modal = Some(Modal::Select { title, items, filter: String::new(), selected, reply: Some(reply) });
            }
            UiCmd::Input { title, placeholder, secret, reply } => {
                self.modal =
                    Some(Modal::Input { title, editor: Editor::new(), secret, placeholder, reply: Some(reply) });
            }
            UiCmd::Overlay { title, node } => self.modal = Some(Modal::Info { title, node, scroll: 0 }),
            UiCmd::SetEditor { text } => self.editor.set_text(&text),
            UiCmd::EditorConfig { prompt, placeholder, busy_placeholder, border } => {
                if let Some(p) = prompt {
                    self.editor_prompt = p;
                }
                if placeholder.is_some() {
                    self.editor_placeholder = placeholder;
                }
                if busy_placeholder.is_some() {
                    self.editor_busy_placeholder = busy_placeholder;
                }
                if border.is_some() {
                    self.editor_border = border;
                }
            }
            UiCmd::EditorHint { text } => self.hint = if text.is_empty() { None } else { Some(text) },
            UiCmd::Bind { key, action } => {
                self.keymap.insert(key, action);
            }
            UiCmd::Unbind { key } => {
                self.keymap.remove(&key);
            }
            UiCmd::ThemeChanged => {}
            UiCmd::Clear => {
                self.blocks.clear();
                self.committed = 0;
                self.renderer.clear_screen();
            }
            UiCmd::Exit => self.quit = true,
            UiCmd::NotifyOs { text } => {
                // OSC 9 (iTerm2, WezTerm, Ghostty, kitty, …); BEL as a fallback nudge
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                let mut o = std::io::stdout();
                let _ = write!(o, "\x1b]9;{clean}\x07\x07");
                let _ = o.flush();
            }
        }
    }

    // --------------------------------------------------------------
    // input
    // --------------------------------------------------------------
    fn emit(&self, event: &'static str, payload: serde_json::Value) {
        let h = self.host.clone();
        tokio::task::spawn_local(async move { h.emit_json(event, payload).await });
    }

    fn submit(&mut self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.completion = None;
        let images: Vec<serde_json::Value> = self.attachments.drain(..).map(|(_, v)| v).collect();
        let h = self.host.clone();
        tokio::task::spawn_local(async move { h.submit_with(&text, images).await });
    }

    fn request_completion(&mut self, force: bool) {
        let Some((start, token)) = self.editor.current_token() else {
            self.completion = None;
            return;
        };
        let (row, _) = self.editor.cursor();
        let auto = token.starts_with('@') || (token.starts_with('/') && start == 0 && row == 0);
        if !auto && !force {
            self.completion = None;
            return;
        }
        self.completion_seq += 1;
        let seq = self.completion_seq;
        let h = self.host.clone();
        let tx = self.app_tx.clone();
        let payload =
            serde_json::json!({ "token": token, "start": start, "line_index": row, "text": self.editor.raw_text() });
        tokio::task::spawn_local(async move {
            let res = h.bail_json("input/complete", payload).await;
            let mut items = vec![];
            if let Some(serde_json::Value::Array(a)) = res {
                for it in a {
                    let label = it.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let insert =
                        it.get("insert").and_then(|v| v.as_str()).map(str::to_string).unwrap_or_else(|| label.clone());
                    let detail = it.get("detail").and_then(|v| v.as_str()).map(str::to_string);
                    items.push((label, insert, detail));
                }
            }
            let _ = tx.send(AppMsg::Completions(seq, items));
        });
    }

    fn run_action(&mut self, action: &str) -> bool {
        match action {
            "interrupt" => {
                if self.completion.is_some() {
                    self.completion = None;
                } else {
                    self.emit("key/interrupt", serde_json::json!({}));
                }
            }
            "transcript" => self.transcript_overlay(),
            "clear-or-quit" => {
                if !self.editor.is_empty() {
                    self.editor.clear();
                } else if self.working.is_some() {
                    self.emit("key/interrupt", serde_json::json!({}));
                } else if self.quit_armed.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    self.quit = true;
                } else {
                    self.quit_armed = Some(Instant::now());
                    self.notice = Some(("Press Ctrl+C again to exit".into(), "info".into(), Instant::now()));
                }
            }
            "quit-if-empty" => {
                if self.editor.is_empty() {
                    self.quit = true;
                } else {
                    return false;
                }
            }
            "quit" => self.quit = true,
            "redraw" => {
                self.renderer.clear_screen();
                for b in &mut self.blocks[..self.committed] {
                    let _ = b;
                }
            }
            "follow-up" => {
                let text = self.editor.text();
                self.editor.clear();
                if !text.trim().is_empty() {
                    self.history.push(text.clone());
                    self.emit("input/follow-up", serde_json::json!({ "text": text }));
                }
            }
            "complete" => {
                if let Some(c) = self.completion.take() {
                    self.accept_completion(c);
                } else {
                    self.request_completion(true);
                }
            }
            "newline" => self.editor.insert_str("\n"),
            "external-editor" => self.external_editor(),
            "paste-image" => match mare_binding::image::from_clipboard(2000) {
                Ok(Some(img)) => self.attach(img),
                Ok(None) => return false, // no image: let the editor handle the key
                Err(e) => self.notice = Some((format!("clipboard: {e}"), "warning".into(), Instant::now())),
            },
            other => self.emit_key(other),
        }
        true
    }

    fn emit_key(&self, action: &str) {
        let h = self.host.clone();
        let action = action.to_string();
        tokio::task::spawn_local(async move {
            if action.starts_with("fn:") {
                // Lua function bound with mare.keymap.set
                h.emit_json("key/press", serde_json::json!({ "action": action })).await
            } else {
                h.emit_json(&format!("key/{action}"), serde_json::json!({})).await
            }
        });
    }

    fn accept_completion(&mut self, c: Completion) {
        if let Some((_, insert, _)) = c.items.get(c.selected) {
            self.editor.replace_current_token(insert);
        }
    }

    fn attach(&mut self, img: mare_binding::image::Encoded) {
        let n = self.attachments.len() + 1;
        let kind = img.mime.trim_start_matches("image/");
        let label = format!("image #{n} ({kind} {}×{})", img.width, img.height);
        let block = serde_json::json!({ "type": "image", "data": img.data, "mime": img.mime });
        self.attachments.push((label, block));
    }

    /// Ctrl+G: suspend the TUI, edit the input in $VISUAL/$EDITOR, put the result back.
    fn external_editor(&mut self) {
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let path = std::env::temp_dir().join(format!("mare-input-{}.md", std::process::id()));
        if std::fs::write(&path, self.editor.raw_text()).is_err() {
            return;
        }
        self.renderer.erase();
        let _ = terminal::disable_raw_mode();
        let mut parts = editor.split_whitespace();
        let status = match parts.next() {
            Some(cmd) => std::process::Command::new(cmd).args(parts).arg(&path).status().ok(),
            None => None,
        };
        let _ = terminal::enable_raw_mode();
        self.renderer.invalidate();
        if status.is_some_and(|s| s.success())
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            self.editor.set_text(text.trim_end_matches('\n'));
        }
        let _ = std::fs::remove_file(&path);
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.transcript.is_some() {
            self.handle_transcript_key(key);
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        let ks = key_to_string(&key);
        // completion popup navigation
        if let Some(c) = &mut self.completion {
            match key.code {
                KeyCode::Up => {
                    c.selected = c.selected.checked_sub(1).unwrap_or(c.items.len().saturating_sub(1));
                    return;
                }
                KeyCode::Down => {
                    c.selected = (c.selected + 1) % c.items.len().max(1);
                    return;
                }
                KeyCode::Enter if key.modifiers.is_empty() => {
                    let c = self.completion.take().unwrap();
                    let is_cmd = c.items.get(c.selected).is_some_and(|i| i.1.starts_with('/'));
                    self.accept_completion(c);
                    if is_cmd && self.editor.raw_text().split_whitespace().count() == 1 {
                        // run a bare command immediately
                        let text = self.editor.text();
                        self.editor.clear();
                        self.submit(text.trim_end().to_string());
                    }
                    return;
                }
                _ => {}
            }
        }
        if let Some(action) = self.keymap.get(&ks).cloned()
            && self.run_action(&action)
        {
            return;
        }
        if key.code == KeyCode::Backspace && self.editor.is_empty() && !self.attachments.is_empty() {
            self.attachments.pop();
            return;
        }
        match self.editor.handle_key(key) {
            EditorAction::Submit(text) => self.submit(text),
            EditorAction::Changed => {
                self.hist_idx = None;
                self.request_completion(false);
            }
            EditorAction::HistoryPrev => {
                if self.history.is_empty() {
                    return;
                }
                let idx = match self.hist_idx {
                    None => {
                        self.draft = self.editor.raw_text();
                        self.history.len() - 1
                    }
                    Some(i) => i.saturating_sub(1),
                };
                self.hist_idx = Some(idx);
                self.editor.set_text(&self.history[idx].clone());
            }
            EditorAction::HistoryNext => {
                if let Some(i) = self.hist_idx {
                    if i + 1 < self.history.len() {
                        self.hist_idx = Some(i + 1);
                        self.editor.set_text(&self.history[i + 1].clone());
                    } else {
                        self.hist_idx = None;
                        let d = std::mem::take(&mut self.draft);
                        self.editor.set_text(&d);
                    }
                }
            }
            EditorAction::None | EditorAction::Unhandled => {}
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal.as_mut() else { return };
        let mut close = false;
        match modal {
            Modal::Select { items, filter, selected, reply, .. } => {
                let visible = filter_items(items, filter);
                match key.code {
                    KeyCode::Esc => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    KeyCode::Enter => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(visible.get(*selected).copied());
                        }
                        close = true;
                    }
                    KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
                    KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
                    KeyCode::PageUp => *selected = selected.saturating_sub(10),
                    KeyCode::PageDown => *selected = (*selected + 10).min(visible.len().saturating_sub(1)),
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        filter.push(c);
                        *selected = 0;
                    }
                    KeyCode::Char('c') => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    _ => {}
                }
            }
            Modal::Input { editor, reply, .. } => match key.code {
                KeyCode::Esc => {
                    if let Some(r) = reply.take() {
                        let _ = r.send(None);
                    }
                    close = true;
                }
                _ => {
                    if let EditorAction::Submit(t) = editor.handle_key(key) {
                        if let Some(r) = reply.take() {
                            let _ = r.send(Some(t));
                        }
                        close = true;
                    }
                }
            },
            Modal::Info { scroll, .. } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll += 1,
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => *scroll += 10,
                _ => close = true,
            },
        }
        if close {
            self.modal = None;
        }
    }

    fn handle_paste(&mut self, text: &str) {
        match self.modal.as_mut() {
            Some(Modal::Input { editor, .. }) => editor.insert_str(text.trim_end_matches(['\n', '\r'])),
            Some(Modal::Select { filter, .. }) => filter.push_str(text.lines().next().unwrap_or("")),
            Some(Modal::Info { .. }) => {}
            None => {
                // terminals paste dropped files as (quoted / backslash-escaped) paths
                let trimmed = text.trim();
                let unq = trimmed.trim_matches(|c| c == '\'' || c == '"').replace("\\ ", " ");
                let p = std::path::Path::new(&unq);
                if !unq.contains('\n') && mare_binding::image::is_image_path(p) && p.is_file() {
                    match mare_binding::image::load_path(p, 2000) {
                        Ok(img) => return self.attach(img),
                        Err(e) => self.notice = Some((format!("image: {e}"), "warning".into(), Instant::now())),
                    }
                }
                self.editor.handle_paste(text)
            }
        }
    }

    // --------------------------------------------------------------
    // Ctrl+T transcript (alternate screen, expanded content)
    // --------------------------------------------------------------
    fn transcript_lines(&mut self) -> Vec<Line> {
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let mut lines: Vec<Line> = vec![
            Line::styled(" Transcript (expanded) — ↑/↓ PgUp/PgDn g/G, Esc to close", theme.fg("dim")),
            Line::empty(),
        ];
        let frame = self.frame;
        for b in &mut self.blocks {
            lines.extend(b.render(w, &theme, frame, true).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            lines.push(Line::empty());
        }
        lines
    }

    /// Ctrl+T: expanded transcript on the alternate screen. Non-blocking — the event loop keeps
    /// running (streaming, agent, plugins); content refreshes as blocks change.
    fn transcript_overlay(&mut self) {
        let _ = execute!(std::io::stdout(), terminal::EnterAlternateScreen);
        let n = self.transcript_lines().len();
        self.transcript = Some(n.saturating_sub(self.height.saturating_sub(1)));
    }

    fn close_transcript(&mut self) {
        self.transcript = None;
        let _ = execute!(std::io::stdout(), terminal::LeaveAlternateScreen);
        self.renderer.invalidate();
    }

    fn handle_transcript_key(&mut self, k: KeyEvent) {
        let page = self.height.saturating_sub(1).max(1);
        let max_top = self.transcript_lines().len().saturating_sub(page);
        let Some(top) = self.transcript.as_mut() else { return };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_transcript(),
            KeyCode::Char('t') if k.modifiers.contains(KeyModifiers::CONTROL) => self.close_transcript(),
            KeyCode::Up | KeyCode::Char('k') => *top = top.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *top = (*top + 1).min(max_top),
            KeyCode::PageUp | KeyCode::Char('b') => *top = top.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => *top = (*top + page).min(max_top),
            KeyCode::Char('g') | KeyCode::Home => *top = 0,
            KeyCode::Char('G') | KeyCode::End => *top = max_top,
            _ => {}
        }
    }

    fn render_transcript(&mut self) {
        let lines = self.transcript_lines();
        let page = self.height.saturating_sub(1).max(1);
        let top = self.transcript.unwrap_or(0).min(lines.len().saturating_sub(page));
        let color = self.renderer.color;
        let mut s = String::from("\x1b[?2026h\x1b[H\x1b[2J");
        for (i, l) in lines.iter().skip(top).take(page).enumerate() {
            if i > 0 {
                s.push_str("\r\n");
            }
            s.push_str(&line_to_ansi(l, self.width, color));
        }
        s.push_str("\x1b[?2026l");
        let mut o = std::io::stdout();
        let _ = o.write_all(s.as_bytes());
        let _ = o.flush();
    }

    // --------------------------------------------------------------
    // frame
    // --------------------------------------------------------------
    fn render(&mut self) {
        if self.transcript.is_some() {
            return self.render_transcript();
        }
        let theme = self.theme();
        let w = self.width.max(10);
        let frame = self.frame;

        // 1. commit finished leading blocks into scrollback
        let mut commit: Vec<Line> = vec![];
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            if partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            let lines = self.blocks[idx].render(w, &theme, frame, false);
            commit.extend(lines.into_iter().skip(partial));
            // drop streaming caches of committed blocks to save memory
            self.committed += 1;
        }

        // 1b. a streaming answer taller than the screen: commit its stable prefix early so the
        //     beginning stays readable in scrollback (pi-tui does the same)
        if self.committed < self.blocks.len() {
            let idx = self.committed;
            let budget = self.height.saturating_sub(12).max(6);
            let b = &mut self.blocks[idx];
            if !b.finished && b.node.is_none() && b.kind == "assistant" && b.md.is_some() {
                let lines = b.render(w, &theme, frame, false);
                let stable = b.md.as_ref().map(|m| m.stable_lines()).unwrap_or(0).min(lines.len());
                if lines.len().saturating_sub(b.partial) > budget && stable > b.partial {
                    if b.partial == 0 && (idx > 0 || !commit.is_empty()) {
                        commit.push(Line::empty());
                    }
                    commit.extend(lines[b.partial..stable].iter().cloned());
                    b.partial = stable;
                }
            }
        }

        // 2. live area
        let mut live: Vec<Line> = vec![];
        for i in self.committed..self.blocks.len() {
            let partial = self.blocks[i].partial;
            if i > 0 && partial == 0 {
                live.push(Line::empty());
            }
            live.extend(self.blocks[i].render(w, &theme, frame, false).into_iter().skip(partial));
        }
        if !live.is_empty() || self.committed > 0 {
            live.push(Line::empty());
        }
        // working indicator
        if let Some((label, detail, started)) = &self.working {
            let secs = started.elapsed().as_secs();
            let mut l = Line::new(vec![
                Span::styled(format!("{} ", SPINNER[frame % SPINNER.len()]), theme.fg("MareSpinner")),
                Span::styled(format!("{label}…"), theme.fg("MareSpinner")),
            ]);
            let mut extra = vec![format!("{secs}s")];
            if let Some(d) = detail {
                extra.push(d.clone());
            }
            extra.push("esc to interrupt".into());
            l.push(Span::styled(format!(" ({})", extra.join(" · ")), theme.fg("dim")));
            live.push(l);
        }
        for ((slot, _, _), n) in &self.widgets {
            if slot == "above-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        // notice
        if let Some((text, level, at)) = &self.notice {
            if at.elapsed() < Duration::from_secs(6) {
                let color = match level.as_str() {
                    "error" => "error",
                    "warning" => "warning",
                    "success" => "success",
                    _ => "muted",
                };
                for part in text.lines().take(4) {
                    live.extend(wrap_line(&Line::styled(expand_tabs(part), theme.fg(color)), w));
                }
            } else {
                self.notice = None;
            }
        }

        // completion popup
        if let Some(c) = &self.completion
            && !c.items.is_empty()
        {
            let max = 8;
            let start = c.selected.saturating_sub(max - 1);
            for (i, (label, _, detail)) in c.items.iter().enumerate().skip(start).take(max) {
                let sel = i == c.selected;
                let mut l = Line::new(vec![
                    Span::styled(if sel { "› " } else { "  " }, theme.fg("accent")),
                    Span::styled(label.clone(), if sel { theme.fg("MarePopupSelected") } else { Style::new() }),
                ]);
                if let Some(d) = detail {
                    l.push(Span::styled(format!("  {d}"), theme.fg("dim")));
                }
                live.push(truncate_line(&l, w));
            }
        }

        if !self.attachments.is_empty() && self.modal.is_none() {
            let mut l = Line::new(vec![Span::styled("  📎 ", theme.fg("MareAccent"))]);
            for (i, (label, _)) in self.attachments.iter().enumerate() {
                if i > 0 {
                    l.push(Span::styled(" · ", theme.fg("MareSubtle")));
                }
                l.push(Span::styled(format!("[{label}]"), theme.fg("MareMuted")));
            }
            l.push(Span::styled("  (backspace removes)", theme.fg("MareHint")));
            live.push(truncate_line(&l, w));
        }
        // Popups (select / input / info) are rendered as a bordered box and composited over the
        // live area just above the editor (SPEC §6.1); the area grows temporarily if needed.
        let pw = w.saturating_sub(4).clamp(20, 96);
        let iw = pw.saturating_sub(4);
        let mut pop: Vec<Line> = vec![];
        let mut pop_title = String::new();
        let mut pop_cursor: Option<(usize, usize)> = None;
        match &self.modal {
            Some(Modal::Select { title, items, filter, selected, .. }) => {
                pop_title = title.clone();
                if !filter.is_empty() {
                    pop.push(Line::new(vec![
                        Span::styled("filter: ", theme.fg("MareHint")),
                        Span::raw(filter.clone()),
                    ]));
                }
                let visible = filter_items(items, filter);
                let max = (self.height / 2).clamp(5, 15);
                let start = selected.saturating_sub(max - 1);
                for (vi, &ii) in visible.iter().enumerate().skip(start).take(max) {
                    let it = &items[ii];
                    let sel = vi == *selected;
                    let mut l = Line::new(vec![
                        Span::styled(if sel { "› " } else { "  " }, theme.fg("MarePopupSelected")),
                        Span::styled(it.label.clone(), if sel { theme.fg("MarePopupSelected") } else { Style::new() }),
                    ]);
                    if let Some(d) = &it.detail {
                        l.push(Span::styled(format!("  {d}"), theme.fg("MareDim")));
                    }
                    pop.push(l);
                }
                if visible.len() > max {
                    pop.push(Line::styled(
                        format!("  ({} of {})", (*selected + 1).min(visible.len()), visible.len()),
                        theme.fg("MareDim"),
                    ));
                }
                pop.push(Line::styled(
                    "↑/↓ select · type to filter · enter confirm · esc cancel",
                    theme.fg("MareHint"),
                ));
            }
            Some(Modal::Input { title, editor, secret, placeholder, .. }) => {
                pop_title = title.clone();
                let opts = EditorRenderOpts { placeholder: placeholder.clone(), ..Default::default() };
                let r = if *secret {
                    let mut masked = Editor::new();
                    masked.set_text(&"•".repeat(editor.raw_text().chars().count()));
                    masked.render(iw, &theme, &opts)
                } else {
                    editor.render(iw, &theme, &opts)
                };
                pop_cursor = Some((r.cursor.0 as usize, r.cursor.1 as usize));
                pop.extend(r.lines);
                pop.push(Line::styled("enter confirm · esc cancel", theme.fg("MareHint")));
            }
            Some(Modal::Info { title, node, scroll }) => {
                pop_title = title.clone();
                let lines = render_node(node, iw, &theme, frame);
                let max = self.height.saturating_sub(8).max(5);
                let sc = (*scroll).min(lines.len().saturating_sub(max));
                pop.extend(lines.iter().skip(sc).take(max).cloned());
                pop.push(Line::styled(
                    if lines.len() > max { "↑/↓ scroll · any key to close" } else { "any key to close" },
                    theme.fg("MareHint"),
                ));
            }
            None => {}
        }

        // editor (always drawn; popups sit above it)
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder
                .clone()
                .unwrap_or_else(|| "Steer the agent… (alt+enter: queue follow-up)".into())
        } else {
            self.editor_placeholder.clone().unwrap_or_else(|| "Ask mare anything… (@ files, / commands)".into())
        };
        let opts = EditorRenderOpts {
            prompt: self.editor_prompt.clone(),
            placeholder,
            max_height: (self.height / 3).max(3),
            border_color: self.editor_border.clone(),
        };
        let r = self.editor.render(w, &theme, &opts);
        let mut editor_top = live.len();
        let mut cursor: Option<(usize, usize)> =
            if self.modal.is_none() { Some((live.len() + r.cursor.0 as usize, r.cursor.1 as usize)) } else { None };
        live.extend(r.lines);

        if self.modal.is_some() {
            let border = theme.fg("MareBorder");
            let title = truncate_str(&pop_title, pw.saturating_sub(6), "…");
            let tw = str_width(&title);
            let mut boxed: Vec<Line> = vec![Line::new(vec![
                Span::styled("╭─ ", border),
                Span::styled(title, theme.fg("MarePopupTitle")),
                Span::styled(format!(" {}╮", "─".repeat(pw.saturating_sub(tw + 5))), border),
            ])];
            for l in &pop {
                let l = truncate_line(l, iw);
                let pad = iw.saturating_sub(l.width());
                let mut row = Line::new(vec![Span::styled("│ ", border)]);
                row.spans.extend(l.spans);
                row.push(Span::raw(" ".repeat(pad)));
                row.push(Span::styled(" │", border));
                boxed.push(row);
            }
            boxed.push(Line::styled(format!("╰{}╯", "─".repeat(pw.saturating_sub(2))), border));
            // grow the live area if there is not enough room above the editor
            if editor_top < boxed.len() {
                let extra = boxed.len() - editor_top;
                for _ in 0..extra {
                    live.insert(editor_top, Line::empty());
                }
                editor_top += extra;
            }
            let x = (w.saturating_sub(pw)) / 2;
            let top = editor_top - boxed.len();
            for (i, b) in boxed.iter().enumerate() {
                live[top + i] = overlay_line(&live[top + i], x, b);
            }
            if let Some((cr, cc)) = pop_cursor {
                cursor = Some((top + 1 + cr, x + 2 + cc));
            }
        }
        for ((slot, _, _), n) in &self.widgets {
            if slot == "below-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        // status bar
        live.push(self.status_line(w, &theme, frame));

        // cap to the terminal height (keep the bottom: editor + status)
        let max_h = self.height.saturating_sub(1).max(4);
        if live.len() > max_h {
            let cut = live.len() - max_h;
            live.drain(..cut);
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        self.renderer.draw(&commit, &live, cursor);
    }

    fn status_line(&self, w: usize, theme: &Theme, frame: usize) -> Line {
        let sep = Span::styled(" · ", theme.fg("subtle"));
        let mut left: Vec<Span> = vec![Span::raw("  ")];
        let mut right: Vec<Span> = vec![];
        for ((align, _, _), n) in &self.status {
            let spans: Vec<Span> =
                render_node(n, w, theme, frame).into_iter().next().map(|l| l.spans).unwrap_or_default();
            if spans.is_empty() {
                continue;
            }
            let target = if align == "right" { &mut right } else { &mut left };
            if target.len() > 1 || (align == "right" && !target.is_empty()) {
                target.push(sep.clone());
            }
            target.extend(spans);
        }
        if let Some(h) = &self.hint {
            left.push(sep.clone());
            left.push(Span::styled(h.clone(), theme.fg("dim")));
        }
        let lw: usize = left.iter().map(Span::width).sum();
        let rw: usize = right.iter().map(Span::width).sum();
        let mut l = Line::new(left);
        if lw + rw + 2 < w {
            l.push(Span::raw(" ".repeat(w - lw - rw - 1)));
            for s in right {
                l.push(s);
            }
        }
        truncate_line(&l, w)
    }
}

fn node_has_spinner(n: &Node) -> bool {
    match n {
        Node::Spinner(_) => true,
        Node::Lines(v) => v.iter().any(node_has_spinner),
        Node::Indent { child, .. } | Node::Clip { child, .. } => node_has_spinner(child),
        _ => false,
    }
}

fn filter_items(items: &[SelectItem], filter: &str) -> Vec<usize> {
    if filter.is_empty() {
        return (0..items.len()).collect();
    }
    let f = filter.to_lowercase();
    let words: Vec<&str> = f.split_whitespace().collect();
    (0..items.len())
        .filter(|&i| {
            let hay = format!("{} {}", items[i].label, items[i].detail.as_deref().unwrap_or("")).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .collect()
}

struct TermGuard {
    enhanced: bool,
}

impl TermGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, crossterm::event::EnableBracketedPaste, crossterm::event::EnableFocusChange)?;
        let enhanced = matches!(terminal::supports_keyboard_enhancement(), Ok(true));
        if enhanced {
            let _ = execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
        }
        // restore the terminal if we panic
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = terminal::disable_raw_mode();
            let _ =
                execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste, terminal::LeaveAlternateScreen);
            prev(info);
        }));
        Ok(Self { enhanced })
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        if self.enhanced {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, crossterm::event::DisableBracketedPaste, crossterm::event::DisableFocusChange);
        let _ = terminal::disable_raw_mode();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
    }
}

pub async fn run(opts: HostOptions, initial_prompt: Option<String>) -> Result<i32> {
    let ui = UiShared::new();
    let (tx, mut ui_rx) = mpsc::unbounded_channel();
    *ui.tx.write().unwrap() = Some(tx);
    let (w, h) = terminal::size().unwrap_or((100, 40));
    ui.width.store(w, std::sync::atomic::Ordering::Relaxed);
    ui.height.store(h, std::sync::atomic::Ordering::Relaxed);

    let guard = TermGuard::enter()?;
    let host = match Host::with_ui(opts, ui.clone()).await {
        Ok(h) => h,
        Err(e) => {
            drop(guard);
            return Err(e);
        }
    };
    // keymap comes entirely from Lua (mare.keymap.set — defaults included); later changes
    // arrive as UiCmd::Bind / Unbind
    let keymap = ui.keymap.read().unwrap().clone();
    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    let mut app = App {
        host: host.clone(),
        ui: ui.clone(),
        blocks: vec![],
        committed: 0,
        widgets: BTreeMap::new(),
        status: BTreeMap::new(),
        working: None,
        notice: None,
        editor: Editor::new(),
        hint: None,
        modal: None,
        completion: None,
        completion_seq: 0,
        keymap,
        history: load_history(),
        hist_idx: None,
        draft: String::new(),
        renderer: Renderer::new(w as usize),
        frame: 0,
        width: w as usize,
        height: h as usize,
        quit_armed: None,
        quit: false,
        transcript: None,
        editor_prompt: "> ".into(),
        editor_placeholder: None,
        editor_busy_placeholder: None,
        editor_border: None,
        attachments: vec![],
        app_tx,
    };
    for p in host.kernel.problems() {
        app.notice = Some((p, "warning".into(), Instant::now()));
    }
    if let Some(p) = initial_prompt {
        let h2 = host.clone();
        tokio::task::spawn_local(async move { h2.submit(&p).await });
    }

    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        if dirty {
            let since = last_draw.elapsed();
            if since >= Duration::from_millis(16) {
                app.render();
                last_draw = Instant::now();
                dirty = false;
            }
        }
        if app.quit {
            break;
        }
        let animating = app.animating() || app.notice.is_some();
        let redraw_in = if dirty {
            Duration::from_millis(16).saturating_sub(last_draw.elapsed())
        } else {
            Duration::from_secs(3600)
        };
        tokio::select! {
            ev = events.next() => {
                match ev {
                    Some(Ok(Event::Key(k))) => app.handle_key(k),
                    Some(Ok(Event::Paste(s))) => app.handle_paste(&s),
                    Some(Ok(Event::FocusGained)) => ui.focused.store(true, std::sync::atomic::Ordering::Relaxed),
                    Some(Ok(Event::FocusLost)) => ui.focused.store(false, std::sync::atomic::Ordering::Relaxed),
                    Some(Ok(Event::Resize(nw, nh))) => {
                        app.width = nw as usize;
                        app.height = nh as usize;
                        ui.width.store(nw, std::sync::atomic::Ordering::Relaxed);
                        ui.height.store(nh, std::sync::atomic::Ordering::Relaxed);
                        app.renderer.resize(nw as usize);
                        app.emit("ui/resize", serde_json::json!({ "width": nw, "height": nh }));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                }
                dirty = true;
            }
            Some(cmd) = ui_rx.recv() => {
                app.handle_cmd(cmd);
                while let Ok(c) = ui_rx.try_recv() {
                    app.handle_cmd(c);
                }
                dirty = true;
            }
            Some(msg) = app_rx.recv() => {
                match msg {
                    AppMsg::Completions(seq, items) => {
                        if seq == app.completion_seq {
                            app.completion = if items.is_empty() { None } else { Some(Completion { items, selected: 0 }) };
                        }
                    }
                }
                dirty = true;
            }
            _ = tick.tick(), if animating => {
                app.frame = app.frame.wrapping_add(1);
                dirty = true;
            }
            _ = tokio::time::sleep(redraw_in), if dirty => {}
        }
    }

    if app.transcript.is_some() {
        app.close_transcript();
    }
    // final: commit everything still live so the scrollback is complete
    for b in &mut app.blocks {
        b.finished = true;
    }
    app.working = None;
    app.renderer.erase();
    {
        let theme = app.theme();
        let w = app.width;
        let mut commit = vec![];
        while app.committed < app.blocks.len() {
            if app.committed > 0 {
                commit.push(Line::empty());
            }
            let idx = app.committed;
            let partial = app.blocks[idx].partial;
            commit.extend(app.blocks[idx].render(w, &theme, 0, false).into_iter().skip(partial));
            app.committed += 1;
        }
        app.renderer.draw(&commit, &[], None);
    }
    let _ = host.abort().await;
    drop(guard);
    let h2 = host.clone();
    let _ = tokio::time::timeout(Duration::from_secs(2), async move { h2.shutdown().await }).await;
    Ok(0)
}
