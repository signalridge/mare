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
use mare_shared::ui::{BlockPatch, Node, SelectItem, SelectReply, SelectTab, UiCmd, UiShared};
use mare_tui::editor::{Editor, EditorAction, EditorRenderOpts};
use mare_tui::frame;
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
    /// for "Thought for N s" (thinking blocks)
    started: Instant,
    ended: Option<Instant>,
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
        // /show-thinking: finished thinking shows its expanded form instead of "Thought for N s"
        let expanded =
            expanded || (self.kind == "thinking" && SHOW_THINKING.load(std::sync::atomic::Ordering::Relaxed));
        if expanded && let Some(e) = &self.expanded {
            return render_node(e, width, theme, frame);
        }
        if let Some(n) = &self.node {
            return render_node(n, width, theme, frame);
        }
        let Some(md) = self.md.as_mut() else { return vec![] };
        match self.kind.as_str() {
            "thinking" => {
                let style = theme.fg("MareThinking");
                let show = expanded || SHOW_THINKING.load(std::sync::atomic::Ordering::Relaxed);
                // finished thinking folds to one line (Cursor / Claude Code); /show-thinking or
                // the expanded view shows the text
                if self.finished && !show {
                    let secs = self.ended.unwrap_or_else(Instant::now).duration_since(self.started).as_secs().max(1);
                    return vec![Line::new(vec![
                        Span::styled("◇ ", style),
                        Span::styled(format!("Thought for {secs}s"), style),
                        Span::styled("  (ctrl+o to expand)", theme.fg("dim")),
                    ])];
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
                prefix_lines(inner, Span::styled("● ", theme.fg("MareAssistantMarker")), Span::raw("  "))
            }
        }
    }
}

/// `/show-thinking`: render thinking blocks in full instead of folded (set via `mare.ui.flag`).
static SHOW_THINKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
        /// tabbed views; `items`/`selected` hold the active tab's (SPEC §6.3.1)
        tabs: Vec<SelectTab>,
        tab: usize,
        /// "list" | "confirm"
        kind: String,
        /// `/` pressed (or typing): the border turns to the search color
        searching: bool,
        reply: Option<oneshot::Sender<Option<SelectReply>>>,
    },
    /// `?`: every key of the current context, searchable; Enter runs it (lazygit keybindings menu)
    Help {
        items: Vec<SelectItem>,
        acts: Vec<HelpAct>,
        filter: String,
        selected: usize,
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

/// What a `?` help entry does when chosen.
enum HelpAct {
    /// replay a key in the context the help was opened from
    Key(KeyEvent),
    /// run a keymap action
    Action(String),
}

struct CompletionItem {
    /// icon and named style from the completion source (file type colors, SPEC §6.3.1)
    icon: Option<String>,
    style: Option<String>,
    label: String,
    insert: String,
    detail: Option<String>,
    /// grey argument hint after the label (`/model [name]`)
    hint: Option<String>,
    /// Enter on a bare command runs it right away (command metadata `auto_execute`)
    auto_execute: bool,
}

struct Completion {
    items: Vec<CompletionItem>,
    selected: usize,
}

enum AppMsg {
    Completions(u64, Vec<CompletionItem>),
    SetEditor(String),
}

struct App {
    host: Arc<Host>,
    ui: Arc<UiShared>,
    blocks: Vec<Block>,
    committed: usize,
    widgets: BTreeMap<(String, i64, String), Node>,
    status: BTreeMap<(String, i64, String), Node>,
    working: Option<(String, Option<String>, Instant)>,
    /// notification cards (newest last), auto-dismissed (SPEC §6.3.1)
    notices: Vec<(String, String, Instant)>,
    editor: Editor,
    hint: Option<String>,
    modal: Option<Modal>,
    /// modals under the current one (`?` help opened from a list returns to it)
    modal_stack: Vec<Modal>,
    /// which-key: a prefix key of multi-key bindings was pressed (`ctrl+x` of `ctrl+x g`)
    pending_prefix: Option<String>,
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
    /// Ctrl+O: compact vs expanded tool output / thinking for everything still on screen
    expand_all: bool,
    /// Ctrl+Z: the loop hands the terminal back and stops the process (SIGTSTP)
    suspend_requested: bool,
    /// Ctrl+T transcript open (top line index)
    transcript: Option<usize>,
    /// plugin-supplied transcript content (mare.ui.transcript) shown instead of the blocks
    transcript_src: Option<(String, Node)>,
    editor_prompt: String,
    editor_placeholder: Option<String>,
    editor_busy_placeholder: Option<String>,
    editor_border: Option<String>,
    /// image attachments for the next message: (label, image block)
    attachments: Vec<(String, serde_json::Value)>,
    image_counter: usize,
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

    fn push_notice(&mut self, n: (String, String, Instant)) {
        // same text again: refresh instead of stacking a duplicate card
        self.notices.retain(|(t, _, _)| *t != n.0);
        self.notices.push(n);
        if self.notices.len() > 4 {
            self.notices.remove(0);
        }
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
                let mut b = Block {
                    id,
                    kind,
                    node: None,
                    md: None,
                    expanded: None,
                    finished: false,
                    started: Instant::now(),
                    ended: None,
                    partial: 0,
                };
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
                    b.ended.get_or_insert_with(Instant::now);
                }
            }
            UiCmd::Flag { name, value } => match name.as_str() {
                "show_thinking" => SHOW_THINKING.store(value, std::sync::atomic::Ordering::Relaxed),
                "expand_all" => self.expand_all = value,
                _ => {}
            },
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
                    started: Instant::now(),
                    ended: None,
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
            UiCmd::Notify { text, level } => self.push_notice((text, level, Instant::now())),
            UiCmd::Select { title, mut items, selected, filter, mut tabs, tab, kind, reply } => {
                // with an initial filter, start at the best match
                let mut selected = if filter.is_empty() { selected } else { 0 };
                let tab = tab.min(tabs.len().saturating_sub(1));
                if let Some(t) = tabs.get_mut(tab) {
                    items = std::mem::take(&mut t.items);
                    selected = t.selected;
                }
                self.modal = Some(Modal::Select {
                    title,
                    items,
                    filter,
                    selected,
                    tabs,
                    tab,
                    kind,
                    searching: false,
                    reply: Some(reply),
                });
            }
            UiCmd::Input { title, placeholder, secret, reply } => {
                self.modal =
                    Some(Modal::Input { title, editor: Editor::new(), secret, placeholder, reply: Some(reply) });
            }
            UiCmd::Overlay { title, node } => self.modal = Some(Modal::Info { title, node, scroll: 0 }),
            UiCmd::TranscriptView { title, node } => {
                let same = self.transcript.is_some() && self.transcript_src.as_ref().is_some_and(|(t, _)| *t == title);
                // following the end (live tail) keeps following after a refresh
                let page = self.height.saturating_sub(1).max(1);
                let at_end = same && self.transcript.unwrap_or(0) + page >= self.transcript_lines().len();
                *self.ui.transcript_title.write().unwrap() = Some(title.clone());
                self.transcript_src = Some((title, node));
                if !same {
                    self.transcript_overlay();
                } else if at_end {
                    let n = self.transcript_lines().len();
                    self.transcript = Some(n.saturating_sub(page));
                }
            }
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
            UiCmd::Title { text } => {
                // OSC 2 sets the window title; control characters are stripped
                let t: String = text.chars().filter(|c| !c.is_control()).collect();
                let mut o = std::io::stdout();
                let _ = write!(o, "\x1b]2;{t}\x07");
                let _ = o.flush();
            }
            UiCmd::NotifyOs { text, protocol } => {
                // Windows: a terminal that can't show OSC notifications (legacy conhost, anything
                // but Windows Terminal) gets a native balloon/toast instead; "native" forces it
                if native_notification(&protocol) && mare_binding::platform::notify_native("mare", &text) {
                    return;
                }
                // OSC 9 / 777 / 99 with tmux & screen passthrough; BEL as a fallback nudge
                let seq = mare_tui::term::notification_sequence("mare", &text, &protocol);
                let mut o = std::io::stdout();
                let _ = write!(o, "{seq}\x07");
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
        let images = self.take_images(&text);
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
                    let s = |k: &str| it.get(k).and_then(|v| v.as_str()).map(str::to_string);
                    let auto_execute = it.get("auto_execute").and_then(|v| v.as_bool()).unwrap_or(false);
                    items.push(CompletionItem {
                        icon: s("icon"),
                        style: s("style"),
                        label,
                        insert,
                        detail: s("detail"),
                        hint: s("hint"),
                        auto_execute,
                    });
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
            "toggle-expand" => {
                // Ctrl+O: one switch for the whole conversation — live blocks re-render now,
                // later blocks commit in the chosen form (Ctrl+T still opens the full transcript)
                self.expand_all = !self.expand_all;
                let mode = if self.expand_all { "expanded" } else { "compact" };
                self.push_notice((format!("Tool output: {mode}"), "info".into(), Instant::now()));
            }
            "clear-or-quit" => {
                if !self.editor.is_empty() {
                    self.editor.clear();
                } else if self.working.is_some() {
                    self.emit("key/interrupt", serde_json::json!({}));
                } else if self.quit_armed.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    self.quit = true;
                } else {
                    self.quit_armed = Some(Instant::now());
                    self.push_notice(("Press Ctrl+C again to exit".into(), "info".into(), Instant::now()));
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
            "suspend" if cfg!(windows) => {
                self.push_notice(("Ctrl+Z (suspend) is not supported on Windows".into(), "info".into(), Instant::now()))
            }
            "suspend" => self.suspend_requested = true,
            "redraw" => {
                self.renderer.clear_screen();
                for b in &mut self.blocks[..self.committed] {
                    let _ = b;
                }
            }
            "steer" => {
                // send now, injected into the running turn (Enter queues instead)
                let text = self.editor.text();
                self.editor.clear();
                let images = self.take_images(&text);
                if !text.trim().is_empty() {
                    self.history.push(text.clone());
                    self.emit("input/steer", serde_json::json!({ "text": text, "images": images }));
                }
            }
            "history-search" => self.history_search(),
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
                Err(e) => self.push_notice((format!("clipboard: {e}"), "warning".into(), Instant::now())),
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
        if let Some(it) = c.items.get(c.selected) {
            self.editor.replace_current_token(&it.insert);
        }
    }

    /// Ctrl+R: reverse history search (Claude Code). Reuses the filterable select popup:
    /// type to filter, Enter puts the entry in the editor.
    fn history_search(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let entries: Vec<String> =
            self.history.iter().rev().filter(|h| seen.insert((*h).clone())).take(500).cloned().collect();
        let items =
            entries.iter().map(|h| SelectItem { label: h.replace('\n', " ⏎ "), detail: None, preview: None }).collect();
        let (tx, rx) = oneshot::channel();
        self.modal = Some(Modal::Select {
            title: "Search history (type to filter)".into(),
            items,
            filter: String::new(),
            selected: 0,
            tabs: vec![],
            tab: 0,
            kind: "list".into(),
            searching: true,
            reply: Some(tx),
        });
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_local(async move {
            if let Ok(Some(r)) = rx.await
                && let Some(text) = entries.get(r.index)
            {
                let _ = app_tx.send(AppMsg::SetEditor(text.clone()));
            }
        });
    }

    /// Images live in the input as an atomic `[Image #N]` marker; deleting the marker drops the
    /// attachment (SPEC §6.8). The marker stays in the text so the model can refer to it.
    fn attach(&mut self, img: mare_binding::image::Encoded) {
        self.image_counter += 1;
        let token = format!("[Image #{}]", self.image_counter);
        let block = serde_json::json!({ "type": "image", "data": img.data, "mime": img.mime });
        self.editor.insert_token(&token, &token);
        self.attachments.push((token, block));
    }

    /// Attachments whose marker is still in `text` (the rest were deleted by the user).
    fn take_images(&mut self, text: &str) -> Vec<serde_json::Value> {
        let all = std::mem::take(&mut self.attachments);
        if all.is_empty() {
            return vec![];
        }
        self.image_counter = 0;
        all.into_iter().filter(|(tok, _)| text.contains(tok.as_str())).map(|(_, v)| v).collect()
    }

    /// Ctrl+G: suspend the TUI, edit the input in $VISUAL/$EDITOR, put the result back.
    fn external_editor(&mut self) {
        // mare.o.editor, then $VISUAL / $EDITOR, then vi
        let configured = self
            .host
            .lua()
            .load("local o = mare.o; return o and o.editor")
            .eval::<Option<String>>()
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let editor = configured
            .or_else(|| std::env::var("VISUAL").ok())
            .or_else(|| std::env::var("EDITOR").ok())
            .unwrap_or_else(|| "vi".into());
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
        // which-key (Yazi): after a prefix of multi-key bindings (`ctrl+x` of `ctrl+x g`), the next
        // key completes the sequence; Esc or an unbound key cancels
        if let Some(p) = self.pending_prefix.take() {
            if key.code != KeyCode::Esc
                && let Some(a) = self.keymap.get(&format!("{p} {ks}")).cloned()
            {
                self.run_action(&a);
            }
            return;
        }
        if !self.keymap.contains_key(&ks) {
            let prefix = format!("{ks} ");
            if self.keymap.keys().any(|k| k.starts_with(&prefix)) {
                self.pending_prefix = Some(ks);
                return;
            }
        }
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
                    let auto = c.items.get(c.selected).is_some_and(|i| i.insert.starts_with('/') && i.auto_execute);
                    self.accept_completion(c);
                    if auto && self.editor.raw_text().split_whitespace().count() == 1 {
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
        // Ctrl+R while browsing history (↑) searches it; otherwise Ctrl+R is whatever the keymap
        // says (the review page by default)
        if self.hist_idx.is_some() && ks == "ctrl+r" {
            self.history_search();
            return;
        }
        if let Some(action) = self.keymap.get(&ks).cloned()
            && self.run_action(&action)
        {
            return;
        }
        // queued messages (SPEC §6.8): with an empty input, ↑ takes the last queued message back
        // for editing and Enter opens send-now / steer / interrupt-and-send
        if self.editor.is_empty()
            && key.modifiers.is_empty()
            && self.hist_idx.is_none()
            && self.ui.queued.load(std::sync::atomic::Ordering::Relaxed) > 0
        {
            match key.code {
                KeyCode::Up => {
                    self.emit("input/queue-edit", serde_json::json!({}));
                    return;
                }
                KeyCode::Enter => {
                    self.emit("input/queue-menu", serde_json::json!({}));
                    return;
                }
                _ => {}
            }
        }
        // `?` on an empty input: all key bindings (Claude Code "? for shortcuts", lazygit menu)
        if self.editor.is_empty()
            && self.completion.is_none()
            && key.code == KeyCode::Char('?')
            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.open_keymap_help();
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
        let mut open_help = false;
        let mut help_choice: Option<Option<usize>> = None;
        match modal {
            Modal::Select { items, filter, selected, reply, tabs, tab, kind, searching, .. } if kind == "confirm" => {
                let answer = |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, i: Option<usize>| {
                    if let Some(r) = r.take() {
                        let _ = r.send(i.map(|index| SelectReply { index, tab: 0 }));
                    }
                };
                let _ = (items, filter, tabs, tab, searching);
                match key.code {
                    KeyCode::Char('y' | 'Y') => {
                        answer(reply, Some(0));
                        close = true;
                    }
                    KeyCode::Char('n' | 'N') => {
                        answer(reply, Some(1));
                        close = true;
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('h' | 'l') => {
                        *selected = 1 - (*selected).min(1);
                    }
                    KeyCode::Enter => {
                        answer(reply, Some(*selected));
                        close = true;
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        answer(reply, None);
                        close = true;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        answer(reply, None);
                        close = true;
                    }
                    _ => {}
                }
            }
            Modal::Select { items, filter, selected, reply, tabs, tab, searching, .. } => {
                let visible = filter_items(items, filter);
                let switch_tab = |items: &mut Vec<SelectItem>,
                                  selected: &mut usize,
                                  filter: &mut String,
                                  tabs: &mut Vec<SelectTab>,
                                  tab: &mut usize,
                                  next: usize| {
                    if tabs.len() < 2 {
                        return;
                    }
                    tabs[*tab].items = std::mem::take(items);
                    tabs[*tab].selected = *selected;
                    *tab = next % tabs.len();
                    *items = std::mem::take(&mut tabs[*tab].items);
                    *selected = tabs[*tab].selected;
                    filter.clear();
                };
                let n_tabs = tabs.len();
                match key.code {
                    KeyCode::Esc if *searching && !filter.is_empty() => {
                        filter.clear();
                        *searching = false;
                        *selected = 0;
                    }
                    KeyCode::Esc => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    KeyCode::Enter => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(visible.get(*selected).map(|&index| SelectReply { index, tab: *tab }));
                        }
                        close = true;
                    }
                    KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
                    KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
                    KeyCode::PageUp => *selected = selected.saturating_sub(10),
                    KeyCode::PageDown => *selected = (*selected + 10).min(visible.len().saturating_sub(1)),
                    KeyCode::Home => *selected = 0,
                    KeyCode::End => *selected = visible.len().saturating_sub(1),
                    KeyCode::Tab if n_tabs > 1 => switch_tab(items, selected, filter, tabs, tab, *tab + 1),
                    KeyCode::BackTab if n_tabs > 1 => switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1),
                    KeyCode::Char(']') if n_tabs > 1 && !*searching => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::Char('[') if n_tabs > 1 && !*searching => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
                    KeyCode::Char('/') if !*searching => *searching = true,
                    KeyCode::Char('?') if !*searching && filter.is_empty() => open_help = true,
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                        if filter.is_empty() {
                            *searching = false;
                        }
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    // typing filters right away (the search border shows it)
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        filter.push(c);
                        *searching = true;
                        *selected = 0;
                    }
                    _ => {}
                }
            }
            Modal::Help { items, filter, selected, .. } => {
                let visible = filter_items(items, filter);
                match key.code {
                    KeyCode::Esc => help_choice = Some(None),
                    KeyCode::Enter => help_choice = Some(visible.get(*selected).copied()),
                    KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
                    KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        filter.push(c);
                        *selected = 0;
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
        if open_help {
            self.open_modal_help();
            return;
        }
        if let Some(choice) = help_choice {
            let Some(Modal::Help { acts, .. }) = self.modal.take() else { return };
            self.modal = self.modal_stack.pop();
            let mut acts = acts;
            if let Some(i) = choice
                && i < acts.len()
            {
                match acts.swap_remove(i) {
                    HelpAct::Key(k) if self.modal.is_some() => self.handle_modal_key(k),
                    HelpAct::Key(k) => self.handle_key(k),
                    HelpAct::Action(a) => {
                        self.run_action(&a);
                    }
                }
            }
            return;
        }
        if close {
            self.modal = self.modal_stack.pop();
        }
    }

    /// `?` inside a list overlay: its keys, searchable; Enter replays the key in the list.
    fn open_modal_help(&mut self) {
        let tabs = matches!(&self.modal, Some(Modal::Select { tabs, .. }) if tabs.len() > 1);
        let k = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let mut rows: Vec<(&str, &str, KeyEvent)> = vec![
            ("↑", "previous item", k(KeyCode::Up)),
            ("↓", "next item", k(KeyCode::Down)),
            ("PgUp", "page up", k(KeyCode::PageUp)),
            ("PgDn", "page down", k(KeyCode::PageDown)),
            ("Home", "first item", k(KeyCode::Home)),
            ("End", "last item", k(KeyCode::End)),
            ("Enter", "choose the selected item", k(KeyCode::Enter)),
            ("/", "search (fuzzy)", k(KeyCode::Char('/'))),
            ("Esc", "clear search / close", k(KeyCode::Esc)),
        ];
        if tabs {
            rows.push(("Tab ]", "next tab", k(KeyCode::Tab)));
            rows.push(("S-Tab [", "previous tab", k(KeyCode::BackTab)));
        }
        let items = rows
            .iter()
            .map(|(key, desc, _)| SelectItem {
                label: (*key).to_string(),
                detail: Some((*desc).to_string()),
                preview: None,
            })
            .collect();
        let acts = rows.into_iter().map(|(_, _, e)| HelpAct::Key(e)).collect();
        if let Some(m) = self.modal.take() {
            self.modal_stack.push(m);
        }
        self.modal = Some(Modal::Help { items, acts, filter: String::new(), selected: 0 });
    }

    /// `?` on an empty input (Claude Code): every key binding, searchable; Enter runs it.
    fn open_keymap_help(&mut self) {
        let mut binds: Vec<(String, String)> = self.keymap.iter().map(|(k, a)| (k.clone(), a.clone())).collect();
        binds.sort();
        let items = binds
            .iter()
            .map(|(key, action)| SelectItem {
                label: key.clone(),
                detail: Some(if action.starts_with("fn:") { "(lua function)".into() } else { action.clone() }),
                preview: None,
            })
            .collect();
        let acts = binds.into_iter().map(|(_, a)| HelpAct::Action(a)).collect();
        self.modal = Some(Modal::Help { items, acts, filter: String::new(), selected: 0 });
    }

    /// Key hints for the status bar while an overlay is open (lazygit options bar).
    fn modal_hints(&self) -> Vec<(&'static str, &'static str)> {
        match &self.modal {
            Some(Modal::Select { kind, .. }) if kind == "confirm" => {
                vec![("y", "yes"), ("n", "no"), ("←→", "choose"), ("Enter", "confirm"), ("Esc", "cancel")]
            }
            Some(Modal::Select { tabs, searching, .. }) => {
                let mut h = vec![("Enter", "select"), ("↑↓", "move")];
                if *searching {
                    h.push(("Esc", "clear search"));
                } else {
                    h.push(("/", "search"));
                }
                if tabs.len() > 1 {
                    h.push(("Tab", "switch tab"));
                }
                h.push(("Esc", "cancel"));
                h.push(("?", "all keys"));
                h
            }
            Some(Modal::Help { .. }) => vec![("Enter", "run"), ("type", "search"), ("Esc", "back")],
            Some(Modal::Input { .. }) => vec![("Enter", "confirm"), ("Esc", "cancel")],
            Some(Modal::Info { .. }) => vec![("↑↓", "scroll"), ("any key", "close")],
            None => vec![],
        }
    }

    fn handle_paste(&mut self, text: &str) {
        match self.modal.as_mut() {
            Some(Modal::Input { editor, .. }) => editor.insert_str(text.trim_end_matches(['\n', '\r'])),
            Some(Modal::Select { filter, .. }) | Some(Modal::Help { filter, .. }) => {
                filter.push_str(text.lines().next().unwrap_or(""))
            }
            Some(Modal::Info { .. }) => {}
            None => {
                // Cmd+V of a copied image: many terminals deliver an *empty* bracketed paste —
                // fall back to reading the system clipboard for an image (SPEC §6.8)
                if text.trim().is_empty() {
                    if let Ok(Some(img)) = mare_binding::image::from_clipboard(2000) {
                        self.attach(img);
                    }
                    return;
                }
                // terminals paste dropped files as (quoted / backslash-escaped) paths
                let trimmed = text.trim();
                let unq = trimmed.trim_matches(|c| c == '\'' || c == '"').replace("\\ ", " ");
                let p = std::path::Path::new(&unq);
                if !unq.contains('\n') && mare_binding::image::is_image_path(p) && p.is_file() {
                    match mare_binding::image::load_path(p, 2000) {
                        Ok(img) => return self.attach(img),
                        Err(e) => self.push_notice((format!("image: {e}"), "warning".into(), Instant::now())),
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
        let frame = self.frame;
        if let Some((title, node)) = &self.transcript_src {
            let mut lines = vec![
                Line::styled(format!(" {title} — ↑/↓ PgUp/PgDn g/G, Esc to close"), theme.fg("dim")),
                Line::empty(),
            ];
            lines.extend(render_node(node, w, &theme, frame).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            return lines;
        }
        let mut lines: Vec<Line> = vec![
            Line::styled(" Transcript (expanded) — ↑/↓ PgUp/PgDn g/G, Esc to close", theme.fg("dim")),
            Line::empty(),
        ];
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
        self.transcript_src = None;
        *self.ui.transcript_title.write().unwrap() = None;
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
            let lines = self.blocks[idx].render(w, &theme, frame, self.expand_all);
            commit.extend(lines.into_iter().skip(partial));
            // drop streaming caches of committed blocks to save memory
            // scrollback holds the final text; keep only the source (Ctrl+T re-renders on demand)
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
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
            live.extend(self.blocks[i].render(w, &theme, frame, self.expand_all).into_iter().skip(partial));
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
        // notifications: expire old cards (drawn later, over the right of the live area)
        self.notices.retain(|(_, _, at)| at.elapsed() < Duration::from_secs(6));

        // completion popup: a rounded list with icons, file-type colors (Yazi cmp)
        if let Some(c) = &self.completion
            && !c.items.is_empty()
        {
            let cw = w.min(72);
            let rows: Vec<Line> = c
                .items
                .iter()
                .map(|it| {
                    let mut l = Line::new(vec![]);
                    if let Some(ic) = &it.icon {
                        l.push(Span::styled(
                            format!("{ic} "),
                            it.style.as_deref().map(|s| theme.style(s)).unwrap_or_default(),
                        ));
                    }
                    let st = it.style.as_deref().map(|s| theme.style(s)).unwrap_or_default();
                    l.push(Span::styled(it.label.clone(), st));
                    if let Some(h) = &it.hint {
                        l.push(Span::styled(format!(" {h}"), theme.fg("MareHint")));
                    }
                    if let Some(d) = &it.detail {
                        l.push(Span::styled(format!("  {d}"), theme.fg("dim")));
                    }
                    l
                })
                .collect();
            let height = rows.len().min(10);
            let (list, scroll) = frame::list_rows(&rows, Some(c.selected), true, height, cw - 4, &theme);
            let mut o = frame::BoxOpts::new(frame::BorderSet::named(&theme.border), theme.style("MareBorder"));
            let commands = c.items.first().is_some_and(|i| i.insert.starts_with('/'));
            o.title = vec![Span::styled(if commands { "Commands" } else { "Files" }, theme.style("MareTitle"))];
            o.footer = Some(format!("{} of {}", c.selected + 1, c.items.len()));
            o.scroll = Some(scroll);
            o.scrollbar_style = theme.style("MareScrollbar");
            live.extend(frame::boxed(&list, cw, &o));
        }

        // Popups (select / confirm / help / input / info) are rounded panels composited over the
        // live area just above the editor (SPEC §6.1, §6.3.1); the area grows if needed.
        let set = frame::BorderSet::named(&theme.border);
        let mut boxed: Vec<Line> = vec![];
        let mut pop_cursor: Option<(usize, usize)> = None;
        let mut pop_w = w.saturating_sub(4).clamp(20, 96);
        let list_height = (self.height / 2).clamp(5, 15);
        let render_list =
            |items: &[SelectItem], filter: &str, selected: usize, inner: usize| -> (Vec<Line>, frame::Scroll, usize) {
                let visible = filter_items(items, filter);
                let hl = theme.style("MareAccent").bold();
                let rows: Vec<Line> = visible
                    .iter()
                    .map(|&i| {
                        let it = &items[i];
                        let mut l = Line::new(frame::highlight_matches(&it.label, filter, Style::new(), hl));
                        if let Some(d) = &it.detail {
                            l.push(Span::styled("  ", Style::new()));
                            l.spans.extend(frame::highlight_matches(d, filter, theme.style("MareDim"), hl));
                        }
                        l
                    })
                    .collect();
                let n = rows.len();
                let (list, scroll) =
                    frame::list_rows(&rows, Some(selected), true, list_height.min(n.max(1)), inner, &theme);
                (list, scroll, n)
            };
        match &self.modal {
            Some(Modal::Select { title, items, selected, kind, .. }) if kind == "confirm" => {
                // centered dialog: title, then [Y]es [N]o with the current one reversed (Yazi confirm)
                pop_w = w.saturating_sub(4).clamp(24, 60);
                let btn = |label: &str, on: bool| {
                    let st = if on { theme.style("MareSelection").bold().reverse() } else { theme.style("MareMuted") };
                    Span::styled(format!(" {label} "), st)
                };
                let yes = items.first().map(|i| i.label.as_str()).unwrap_or("Yes");
                let no = items.get(1).map(|i| i.label.as_str()).unwrap_or("No");
                let fmt = |s: &str| match s.chars().next() {
                    Some(c) => format!("[{}]{}", c.to_uppercase(), &s[c.len_utf8()..]),
                    None => String::new(),
                };
                let buttons =
                    Line::new(vec![btn(&fmt(yes), *selected == 0), Span::raw("   "), btn(&fmt(no), *selected == 1)]);
                let inner = pop_w - 4;
                let pad = inner.saturating_sub(buttons.width()) / 2;
                let mut content = vec![Line::empty()];
                for part in wrap_line(&Line::raw(title.clone()), inner) {
                    content.push(part);
                }
                content.push(Line::empty());
                content.push(buttons.prefixed(vec![Span::raw(" ".repeat(pad))]));
                let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                o.title = vec![Span::styled("Confirm", theme.style("MareTitle"))];
                boxed = frame::boxed(&content, pop_w, &o);
            }
            Some(Modal::Select { title, items, filter, selected, tabs, tab, searching, .. }) => {
                let preview = filter_items(items, filter).get(*selected).and_then(|&i| items[i].preview.as_ref());
                let wide = w >= 84;
                if preview.is_some() {
                    pop_w = w.saturating_sub(2).clamp(20, 140);
                }
                let list_w = if preview.is_some() && wide { (pop_w * 2 / 5).max(24) } else { pop_w };
                let (mut rows, scroll, n) = render_list(items, filter, *selected, list_w - 4);
                if *searching || !filter.is_empty() {
                    rows.insert(
                        0,
                        Line::new(vec![
                            Span::styled("/ ", theme.style("MareBorderSearch")),
                            Span::raw(filter.clone()),
                            Span::styled("▏", theme.style("MareBorderSearch")),
                        ]),
                    );
                }
                if n == 0 {
                    rows.push(Line::styled("(no matches)", theme.fg("MareDim")));
                }
                let border = if *searching || !filter.is_empty() { "MareBorderSearch" } else { "MareBorderActive" };
                let mut o = frame::BoxOpts::new(set, theme.style(border));
                o.title = if tabs.len() > 1 {
                    let mut t = vec![];
                    for (i, tb) in tabs.iter().enumerate() {
                        if i > 0 {
                            t.push(Span::styled(" │ ", theme.style("MareBorder")));
                        }
                        let st = if i == *tab { theme.style("MareTitle") } else { theme.style("MareDim") };
                        t.push(Span::styled(tb.name.clone(), st));
                    }
                    if !title.is_empty() {
                        t.insert(0, Span::styled(format!("{title}  "), theme.style("MareMuted")));
                    }
                    t
                } else {
                    vec![Span::styled(title.clone(), theme.style("MareTitle"))]
                };
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style("MareDim");
                o.scroll = Some(scroll);
                o.scrollbar_style = theme.style("MareScrollbar");
                let list_box = frame::boxed(&rows, list_w, &o);
                boxed = match preview {
                    Some(pv) => {
                        let pw = if wide { pop_w - list_w - 1 } else { pop_w };
                        let mut lines = render_node(pv, pw - 4, &theme, frame);
                        let max = if wide { list_box.len().saturating_sub(2).max(3) } else { 8 };
                        lines.truncate(max);
                        while wide && lines.len() < max {
                            lines.push(Line::empty());
                        }
                        let mut po = frame::BoxOpts::new(set, theme.style("MareBorder"));
                        po.title = vec![Span::styled("Preview", theme.style("MareMuted"))];
                        let pv_box = frame::boxed(&lines, pw, &po);
                        if wide {
                            frame::split(list_box, pv_box, 1)
                        } else {
                            let mut v = list_box;
                            v.extend(pv_box);
                            v
                        }
                    }
                    None => list_box,
                };
            }
            Some(Modal::Help { items, filter, selected, .. }) => {
                let (mut rows, scroll, n) = render_list(items, filter, *selected, pop_w - 4);
                rows.insert(
                    0,
                    Line::new(vec![
                        Span::styled("/ ", theme.style("MareBorderSearch")),
                        Span::raw(filter.clone()),
                        Span::styled("▏", theme.style("MareBorderSearch")),
                    ]),
                );
                let border = if filter.is_empty() { "MareBorderActive" } else { "MareBorderSearch" };
                let mut o = frame::BoxOpts::new(set, theme.style(border));
                o.title = vec![Span::styled("Keys", theme.style("MareTitle"))];
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style("MareDim");
                o.scroll = Some(scroll);
                o.scrollbar_style = theme.style("MareScrollbar");
                boxed = frame::boxed(&rows, pop_w, &o);
            }
            Some(Modal::Input { title, editor, secret, placeholder, .. }) => {
                let iw = pop_w - 4;
                let opts = EditorRenderOpts { placeholder: placeholder.clone(), ..Default::default() };
                let r = if *secret {
                    let mut masked = Editor::new();
                    masked.set_text(&"•".repeat(editor.raw_text().chars().count()));
                    masked.render(iw, &theme, &opts)
                } else {
                    editor.render(iw, &theme, &opts)
                };
                pop_cursor = Some((r.cursor.0 as usize, r.cursor.1 as usize));
                let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                o.title = vec![Span::styled(title.clone(), theme.style("MareTitle"))];
                boxed = frame::boxed(&r.lines, pop_w, &o);
            }
            Some(Modal::Info { title, node, scroll }) => {
                let lines = render_node(node, pop_w - 4, &theme, frame);
                let max = self.height.saturating_sub(8).max(5);
                let sc = (*scroll).min(lines.len().saturating_sub(max));
                let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
                o.title = vec![Span::styled(title.clone(), theme.style("MareTitle"))];
                if lines.len() > max {
                    o.scroll = Some(frame::Scroll { top: sc, visible: max, total: lines.len() });
                    o.scrollbar_style = theme.style("MareScrollbar");
                    o.footer = Some(format!("{} of {}", (sc + max).min(lines.len()), lines.len()));
                    o.footer_style = theme.style("MareDim");
                }
                let shown: Vec<Line> = lines.iter().skip(sc).take(max).cloned().collect();
                boxed = frame::boxed(&shown, pop_w, &o);
            }
            None => {}
        }
        // which-key popup: continuations of the pending prefix (Yazi `which`)
        if self.modal.is_none()
            && let Some(p) = &self.pending_prefix
        {
            let prefix = format!("{p} ");
            let mut next: Vec<(String, String)> = self
                .keymap
                .iter()
                .filter_map(|(k, a)| k.strip_prefix(&prefix).map(|rest| (rest.to_string(), a.clone())))
                .collect();
            next.sort();
            let rows: Vec<Line> = next
                .iter()
                .map(|(k, a)| {
                    Line::new(vec![
                        Span::styled(format!("{k:<8}"), theme.style("MareKeyHint")),
                        Span::styled(
                            if a.starts_with("fn:") { "(lua function)".to_string() } else { a.clone() },
                            theme.fg("MareMuted"),
                        ),
                    ])
                })
                .collect();
            let mut o = frame::BoxOpts::new(set, theme.style("MareBorderActive"));
            o.title = vec![Span::styled(p.clone(), theme.style("MareTitle"))];
            pop_w = w.saturating_sub(4).clamp(20, 48);
            boxed = frame::boxed(&rows, pop_w, &o);
        }

        // editor (always drawn; popups sit above it)
        let placeholder = if self.working.is_some() {
            self.editor_busy_placeholder
                .clone()
                .unwrap_or_else(|| "Steer the agent… (alt+enter: queue follow-up)".into())
        } else {
            self.editor_placeholder.clone().unwrap_or_else(|| "Ask mare anything… (@ files, / commands, ? keys)".into())
        };
        // bash mode (Claude Code / Kimi): input starting with `!` gets a `!` prompt + accent border
        let bash_mode = self.working.is_none() && self.editor.raw_text().starts_with('!');
        let opts = EditorRenderOpts {
            prompt: if bash_mode { "! ".into() } else { self.editor_prompt.clone() },
            placeholder,
            max_height: (self.height / 3).max(3),
            border_color: if bash_mode { Some("MareAccent".into()) } else { self.editor_border.clone() },
        };
        let r = self.editor.render(w, &theme, &opts);
        let mut editor_top = live.len();
        let mut cursor: Option<(usize, usize)> =
            if self.modal.is_none() { Some((live.len() + r.cursor.0 as usize, r.cursor.1 as usize)) } else { None };
        live.extend(r.lines);

        if !boxed.is_empty() {
            let bw = boxed.iter().map(Line::width).max().unwrap_or(pop_w);
            // grow the live area if there is not enough room above the editor
            if editor_top < boxed.len() {
                let extra = boxed.len() - editor_top;
                for _ in 0..extra {
                    live.insert(editor_top, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            let x = (w.saturating_sub(bw)) / 2;
            let top = editor_top - boxed.len();
            for (i, b) in boxed.iter().enumerate() {
                live[top + i] = overlay_line(&live[top + i], x, b);
            }
            if let Some((cr, cc)) = pop_cursor {
                cursor = Some((top + 1 + cr, x + 2 + cc));
            }
        }
        // notification cards at the right of the live area, newest at the top (Yazi notify)
        if !self.notices.is_empty() {
            let cw = (w / 2).clamp(24, 44).min(w);
            let mut cards: Vec<Line> = vec![];
            for (text, level, _) in self.notices.iter().rev() {
                let (style, name, icon) = match level.as_str() {
                    "error" => ("MareNotifyError", "Error", icon_for(&theme, "error")),
                    "warning" | "warn" => ("MareNotifyWarn", "Warning", icon_for(&theme, "warn")),
                    _ => ("MareNotifyInfo", if level == "success" { "Done" } else { "Info" }, icon_for(&theme, "info")),
                };
                let mut body = vec![];
                for part in text.lines().take(4) {
                    body.extend(wrap_line(&Line::raw(expand_tabs(part)), cw - 4));
                }
                body.truncate(5);
                let mut o = frame::BoxOpts::new(set, theme.style(style));
                o.title = vec![Span::styled(format!("{icon} {name}"), theme.style(style))];
                cards.extend(frame::boxed(&body, cw, &o));
            }
            let room = editor_top;
            if room < cards.len() {
                let extra = cards.len() - room;
                for _ in 0..extra {
                    live.insert(0, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            let x = w.saturating_sub(cw);
            for (i, c) in cards.iter().enumerate() {
                live[i] = overlay_line(&live[i], x, c);
            }
            let _ = editor_top;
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
        // an overlay is open: the status bar becomes its key hints (lazygit options bar)
        let hints = self.modal_hints();
        if !hints.is_empty() {
            let mut l = Line::new(vec![Span::raw(" ")]);
            for (i, (k, d)) in hints.iter().enumerate() {
                if i > 0 {
                    l.push(Span::styled(" │ ", theme.fg("MareSubtle")));
                }
                l.push(Span::styled(*k, theme.style("MareKeyHint")));
                l.push(Span::styled(format!(" {d}"), theme.fg("MareDim")));
            }
            return truncate_line(&l, w);
        }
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

/// OSC 11 background query: ask for the background color, fenced by a DA1 request that every
/// terminal answers, and read the replies from stdin with a hard deadline (`select(2)`, which
/// works on macOS ttys). Returns the background RGB. Runs once, before the event reader starts.
#[cfg(unix)]
fn query_background() -> BgReply {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    if out.write_all(b"\x1b]11;?\x1b\\\x1b[c").and_then(|_| out.flush()).is_err() {
        return (None, vec![]);
    }
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut buf: Vec<u8> = Vec::with_capacity(64);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // SAFETY: plain select(2) on fd 0 with a stack fd_set and timeval
        let ready = unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            libc::FD_ZERO(&mut set);
            libc::FD_SET(0, &mut set);
            let mut tv = libc::timeval { tv_sec: 0, tv_usec: left.as_micros().min(999_999) as _ };
            libc::select(1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv)
        };
        if ready <= 0 {
            break;
        }
        let mut chunk = [0u8; 256];
        // SAFETY: reading into a stack buffer of the given length
        let n = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        // the DA1 reply (`ESC [ ? … c`) comes last: stop as soon as it arrived
        if let Some(i) = buf.windows(3).position(|w| w == b"\x1b[?")
            && buf[i..].contains(&b'c')
        {
            break;
        }
    }
    let rgb = parse_osc11(&String::from_utf8_lossy(&buf));
    (rgb, strip_replies(&buf))
}

#[cfg(not(unix))]
fn query_background() -> BgReply {
    (None, vec![])
}

/// Keys typed while the query ran are in the same buffer as the replies: drop the OSC 11 reply
/// (`ESC ] … BEL|ST`) and the DA1 reply (`ESC [ ? … c`), keep the rest for replay.
#[cfg(any(unix, test))]
fn strip_replies(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(b"\x1b]") {
            let end = buf[i..]
                .iter()
                .position(|&b| b == 0x07)
                .map(|p| i + p + 1)
                .or_else(|| buf[i..].windows(2).position(|w| w == b"\x1b\\").map(|p| i + p + 2));
            i = end.unwrap_or(buf.len());
        } else if buf[i..].starts_with(b"\x1b[?") {
            i = buf[i..].iter().position(|&b| b == b'c').map(|p| i + p + 1).unwrap_or(buf.len());
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    out
}

/// Replay bytes typed during the background query as key presses (text, Enter, Tab, Backspace).
fn replay_keys(app: &mut App, bytes: &[u8]) {
    for k in decode_keys(bytes) {
        app.handle_key(k);
    }
}

/// Raw terminal input bytes → key events, for keys typed while the startup background query
/// owned stdin: text, Enter/Tab/Backspace, Ctrl+letter, Alt+key (ESC prefix), and the common
/// CSI / SS3 sequences (arrows, Home/End, Insert/Delete, PgUp/PgDn, with modifiers).
fn decode_keys(bytes: &[u8]) -> Vec<KeyEvent> {
    let s = String::from_utf8_lossy(bytes);
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let plain = |c: char| -> Option<KeyEvent> {
        Some(match c {
            '\r' | '\n' => KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            '\t' => KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            '\x7f' | '\x08' => KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            c @ '\x01'..='\x1a' => KeyEvent::new(KeyCode::Char((b'a' + (c as u8) - 1) as char), KeyModifiers::CONTROL),
            c if c.is_control() => return None,
            c => KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        })
    };
    // xterm modifier parameter: 1 + (shift 1 | alt 2 | ctrl 4)
    let mods = |m: u32| {
        let m = m.saturating_sub(1);
        let mut k = KeyModifiers::NONE;
        if m & 1 != 0 {
            k |= KeyModifiers::SHIFT;
        }
        if m & 2 != 0 {
            k |= KeyModifiers::ALT;
        }
        if m & 4 != 0 {
            k |= KeyModifiers::CONTROL;
        }
        k
    };
    while i < cs.len() {
        let c = cs[i];
        if c != '\x1b' {
            if let Some(k) = plain(c) {
                out.push(k);
            }
            i += 1;
            continue;
        }
        match cs.get(i + 1) {
            // CSI: ESC [ params final  /  SS3: ESC O final
            Some('[') | Some('O') => {
                let mut j = i + 2;
                while j < cs.len() && (cs[j].is_ascii_digit() || cs[j] == ';') {
                    j += 1;
                }
                let Some(&fin) = cs.get(j) else { break };
                let params: Vec<u32> =
                    cs[i + 2..j].iter().collect::<String>().split(';').filter_map(|p| p.parse().ok()).collect();
                let m = mods(params.get(1).copied().unwrap_or(1));
                let code = match fin {
                    'A' => Some(KeyCode::Up),
                    'B' => Some(KeyCode::Down),
                    'C' => Some(KeyCode::Right),
                    'D' => Some(KeyCode::Left),
                    'H' => Some(KeyCode::Home),
                    'F' => Some(KeyCode::End),
                    'Z' => Some(KeyCode::BackTab),
                    '~' => match params.first().copied().unwrap_or(0) {
                        1 | 7 => Some(KeyCode::Home),
                        2 => Some(KeyCode::Insert),
                        3 => Some(KeyCode::Delete),
                        4 | 8 => Some(KeyCode::End),
                        5 => Some(KeyCode::PageUp),
                        6 => Some(KeyCode::PageDown),
                        _ => None,
                    },
                    _ => None, // other sequences (focus, mouse, …) are dropped
                };
                if let Some(code) = code {
                    out.push(KeyEvent::new(code, m));
                }
                i = j + 1;
            }
            // Alt+key
            Some(&n) if n != '\x1b' => {
                if let Some(mut k) = plain(n) {
                    k.modifiers |= KeyModifiers::ALT;
                    out.push(k);
                }
                i += 2;
            }
            _ => {
                out.push(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                i += 1;
            }
        }
    }
    out
}

/// `ESC ] 11 ; rgb:RRRR/GGGG/BBBB` (1–4 hex digits per channel) → background RGB (0–255).
#[cfg(any(unix, test))]
fn parse_osc11(reply: &str) -> Option<[u8; 3]> {
    let rgb = reply.split("rgb:").nth(1)?;
    let mut parts = rgb.split('/').map(|p| {
        let hex: String = p.chars().take_while(char::is_ascii_hexdigit).collect();
        let max = (1u32 << (4 * hex.len().clamp(1, 4))) - 1;
        u32::from_str_radix(&hex, 16).ok().map(|v| (v as f32 / max as f32 * 255.0).round() as u8)
    });
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// OSC 11 query result: background RGB (if the terminal answered) + keys typed meanwhile.
type BgReply = (Option<[u8; 3]>, Vec<u8>);

/// Dark background? (relative luminance < 0.5)
fn is_dark([r, g, b]: [u8; 3]) -> bool {
    (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0 < 0.5
}

/// Whether an OS notification goes to the desktop instead of the terminal (SPEC §6.8 / §2.2).
fn native_notification(protocol: &str) -> bool {
    match protocol {
        "native" => true,
        "auto" | "" => {
            cfg!(windows)
                && crate::terminal::detect(&|k| std::env::var(k).ok()) != crate::terminal::TermKind::WindowsTerminal
        }
        _ => false,
    }
}

/// Notification icon for the theme's icon set (`mare.o.icons`).
fn icon_for(theme: &Theme, kind: &str) -> &'static str {
    match (theme.icons.as_str(), kind) {
        ("nerd", "error") => "\u{f057}",
        ("nerd", "warn") => "\u{f071}",
        ("nerd", _) => "\u{f05a}",
        ("ascii", "error") => "x",
        ("ascii", "warn") => "!",
        ("ascii", _) => "i",
        (_, "error") => "✖",
        (_, "warn") => "⚠",
        _ => "ℹ",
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

/// Popup filtering: fuzzy (nucleo, like fzf) over label + detail, best matches first; ties keep
/// the original order. Friendly model names live in `detail`, so they match too (SPEC §6.8).
fn filter_items(items: &[SelectItem], filter: &str) -> Vec<usize> {
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
    use nucleo_matcher::{Config, Matcher, Utf32Str};
    if filter.trim().is_empty() {
        return (0..items.len()).collect();
    }
    let pat = Pattern::parse(filter, CaseMatching::Smart, Normalization::Smart);
    let mut m = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, it)| {
            let hay = match &it.detail {
                Some(d) => format!("{} {d}", it.label),
                None => it.label.clone(),
            };
            pat.score(Utf32Str::new(&hay, &mut buf), &mut m).map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}

/// Non-key terminal events (paste, focus, resize).
fn handle_event(app: &mut App, ui: &UiShared, ev: Event) {
    use std::sync::atomic::Ordering::Relaxed;
    match ev {
        Event::Paste(s) => app.handle_paste(&s),
        Event::FocusGained => ui.focused.store(true, Relaxed),
        Event::FocusLost => ui.focused.store(false, Relaxed),
        Event::Resize(nw, nh) => {
            app.width = nw as usize;
            app.height = nh as usize;
            ui.width.store(nw, Relaxed);
            ui.height.store(nh, Relaxed);
            app.renderer.resize(nw as usize);
            app.emit("ui/resize", serde_json::json!({ "width": nw, "height": nh }));
        }
        _ => {}
    }
}

/// Ctrl+Z: restore the terminal, stop the process like any job (SIGTSTP), and re-enter the
/// TUI with a full redraw once the shell continues us (SIGCONT).
fn suspend(app: &mut App, guard: &TermGuard) {
    app.renderer.erase();
    guard.leave();
    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    // execution resumes here after SIGCONT
    guard.reenter();
    if let Ok((w, h)) = terminal::size() {
        app.width = w as usize;
        app.height = h as usize;
        app.ui.width.store(w, std::sync::atomic::Ordering::Relaxed);
        app.ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
        app.renderer.resize(w as usize);
    }
    app.renderer.invalidate();
    app.emit("ui/resume", serde_json::json!({}));
}

struct TermGuard {
    enhanced: bool,
}

impl TermGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, crossterm::event::EnableBracketedPaste, crossterm::event::EnableFocusChange)?;
        // Kitty keyboard protocol: push unconditionally — terminals without it ignore the
        // sequence (auto fallback). Querying support first would block startup for up to 2s on
        // terminals that never answer.
        let _ = execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
        let enhanced = true;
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

impl TermGuard {
    /// Hand the terminal back in its original state (exit, Ctrl+Z).
    fn leave(&self) {
        let mut out = std::io::stdout();
        if self.enhanced {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(out, crossterm::event::DisableBracketedPaste, crossterm::event::DisableFocusChange);
        let _ = terminal::disable_raw_mode();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
    }

    /// Back from a suspend: the same modes `enter` set up.
    fn reenter(&self) {
        let _ = terminal::enable_raw_mode();
        let mut out = std::io::stdout();
        let _ = execute!(out, crossterm::event::EnableBracketedPaste, crossterm::event::EnableFocusChange);
        if self.enhanced {
            let _ = execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
        }
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        self.leave();
    }
}

pub async fn run(
    opts: HostOptions,
    initial_prompt: Option<String>,
    startuptime: Option<std::path::PathBuf>,
) -> Result<i32> {
    let ui = UiShared::new();
    let (tx, mut ui_rx) = mpsc::unbounded_channel();
    *ui.tx.write().unwrap() = Some(tx);
    let (w, h) = terminal::size().unwrap_or((100, 40));
    ui.width.store(w, std::sync::atomic::Ordering::Relaxed);
    ui.height.store(h, std::sync::atomic::Ordering::Relaxed);

    let opts_perf = opts.config.get("perf").cloned().unwrap_or_else(|| serde_json::json!({}));
    let guard = TermGuard::enter()?;
    let host = match Host::with_ui(opts, ui.clone()).await {
        Ok(h) => h,
        Err(e) => {
            drop(guard);
            return Err(e);
        }
    };
    // sudo prompts come back to the TUI's masked input box (SPEC §6.8)
    mare_shared::profile::mark("host ready");
    // askpass (sudo prompts) and the peer socket write files and bind sockets — tens of ms on
    // macOS — so they start right after the first frame (below), not before it (SPEC §3.2.1)
    #[cfg(unix)]
    let mut _askpass: Option<crate::askpass::Guard> = None;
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
        // Windows: one-time hint about the console host / Windows Terminal keys (SPEC §2.2)
        notices: crate::terminal::first_launch_hint(&mare_shared::paths::state_dir())
            .map(|h| (h, "warning".to_string(), Instant::now()))
            .into_iter()
            .collect(),
        editor: Editor::new(),
        hint: None,
        modal: None,
        modal_stack: vec![],
        pending_prefix: None,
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
        suspend_requested: false,
        expand_all: false,
        transcript: None,
        transcript_src: None,
        editor_prompt: "❯ ".into(),
        editor_placeholder: None,
        editor_busy_placeholder: None,
        editor_border: None,
        attachments: vec![],
        image_counter: 0,
        app_tx,
    };
    mare_shared::profile::mark("app state");
    for p in host.kernel.problems() {
        app.push_notice((p, "warning".into(), Instant::now()));
    }
    // submitted after askpass is set up (first frame): tool processes must inherit SUDO_ASKPASS
    let mut initial_prompt = initial_prompt;

    // created after the first frame: the terminal background query (OSC 11) must finish before
    // anything else reads the tty, and must not delay the first frame (SPEC §3.2.1, §6.3.1)
    let mut events: Option<EventStream> = None;
    let mut bg_query: Option<tokio::task::JoinHandle<BgReply>> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut ready_sent = false;
    let mut last_activity = Instant::now();
    let mut gc_done = false;
    let mut hibernated = false;
    let perf = opts_perf.clone();
    let hibernate_after =
        Duration::from_millis(perf.get("hibernate_after_ms").and_then(|v| v.as_u64()).unwrap_or(600_000));
    if let Some(n) = perf.get("highlight_cache").and_then(|v| v.as_u64()) {
        mare_tui::highlight::set_cache_capacity(n as usize);
    }
    // MARE_FRAME_LOG=<file>: one render duration (µs) per line, for `just bench`
    let mut frame_log = std::env::var_os("MARE_FRAME_LOG").and_then(|p| std::fs::File::create(p).ok());
    let mut input_closed = false;
    // SIGTERM / SIGHUP: leave through the normal quit path (terminal restored, app/shutdown)
    let terminate = crate::signals::terminate();
    tokio::pin!(terminate);
    // UI output queued while plugins loaded (welcome line, widgets, status) belongs in the very
    // first frame, not one frame-interval later
    while let Ok(c) = ui_rx.try_recv() {
        app.handle_cmd(c);
    }
    loop {
        if dirty {
            let since = last_draw.elapsed();
            if since >= Duration::from_millis(16) {
                let t0 = Instant::now();
                app.render();
                if let Some(f) = frame_log.as_mut() {
                    let _ = writeln!(f, "{}", t0.elapsed().as_micros());
                }
                last_draw = Instant::now();
                dirty = false;
                if !ready_sent {
                    // first frame drawn: startup-to-input ends here (SPEC §3.2.1 phase 3)
                    ready_sent = true;
                    mare_shared::profile::mark("first frame");
                    // before any tool process can start: sudo prompts come back to the TUI's
                    // masked input box (SPEC §6.8); other sessions can reach this one (SPEC §5.11)
                    #[cfg(unix)]
                    {
                        _askpass = crate::askpass::serve(host.clone())
                            .map_err(|e| tracing::warn!("askpass unavailable: {e}"))
                            .ok();
                    }
                    crate::start_peer(&host);
                    mare_shared::profile::mark("askpass + peer socket");
                    if let Some(p) = initial_prompt.take() {
                        let h2 = host.clone();
                        tokio::task::spawn_local(async move { h2.submit(&p).await });
                    }
                    // phase 4: background work that doesn't affect the first request
                    let h = host.clone();
                    tokio::task::spawn_local(async move {
                        // app/ready (session restore, welcome) runs after the input box is up
                        h.emit_json("app/ready", serde_json::json!({})).await;
                        tokio::task::yield_now().await;
                        mare_shared::profile::mark("ui/ready");
                        h.emit_json("ui/ready", serde_json::json!({})).await;
                    });
                    tokio::task::spawn_blocking(mare_tui::highlight::preload);
                    // flavor = "auto": ask the terminal for its background (dark / light theme) on a
                    // blocking thread — the loop keeps drawing; the key reader starts when it's done
                    let flavor = host.kernel.config().get("flavor").and_then(|v| v.as_str()).map(str::to_string);
                    if flavor.as_deref().unwrap_or("auto") == "auto" && std::env::var_os("MARE_NO_OSC11").is_none() {
                        bg_query = Some(tokio::task::spawn_blocking(query_background));
                    } else {
                        events = Some(EventStream::new());
                    }
                    if let Some(path) = startuptime.clone() {
                        tokio::task::spawn_local(async move {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let _ = std::fs::write(&path, mare_shared::profile::render());
                        });
                    }
                }
            }
        }
        if app.quit {
            break;
        }
        if app.suspend_requested {
            app.suspend_requested = false;
            suspend(&mut app, &guard);
            dirty = true;
            continue;
        }
        // idle housekeeping: one full Lua GC shortly after activity stops; hibernate (drop render
        // caches) after `perf.hibernate_after_ms` idle (SPEC §6.7, jcode SESSION_HIBERNATION)
        let idle = last_activity.elapsed();
        if !gc_done && app.working.is_none() && idle > Duration::from_secs(3) {
            gc_done = true;
            let _ = host.lua().gc_collect();
        }
        if !hibernated && app.working.is_none() && idle > hibernate_after {
            hibernated = true;
            mare_tui::highlight::clear_cache();
            for b in &mut app.blocks[..app.committed] {
                if let Some(md) = b.md.as_mut() {
                    md.drop_cache();
                }
            }
            app.emit("ui/hibernate", serde_json::json!({}));
        }
        let animating = app.animating() || !app.notices.is_empty();
        let redraw_in = if dirty {
            Duration::from_millis(16).saturating_sub(last_draw.elapsed())
        } else {
            Duration::from_secs(3600)
        };
        tokio::select! {
            // input first: typing must never wait behind streaming output (SPEC §6.8)
            biased;
            ev = async {
                match events.as_mut() {
                    Some(e) => e.next().await,
                    None => std::future::pending().await,
                }
            } => {
                let mut ev = ev;
                // handle every input event that is already available before the next frame,
                // so a burst of keys costs one redraw, not one per key
                loop {
                    match ev {
                        Some(Ok(Event::Key(k))) => {
                            last_activity = Instant::now();
                            gc_done = false;
                            hibernated = false;
                            app.handle_key(k)
                        }
                        Some(Ok(other)) => handle_event(&mut app, &ui, other),
                        Some(Err(_)) | None => {
                            input_closed = true;
                            break;
                        }
                    }
                    if app.quit || app.suspend_requested {
                        break;
                    }
                    let Some(es) = events.as_mut() else { break };
                    match futures_util::FutureExt::now_or_never(es.next()) {
                        Some(next) => ev = next,
                        None => break,
                    }
                }
                if input_closed {
                    break;
                }
                dirty = true;
            }
            _ = &mut terminate => {
                app.quit = true;
            }
            res = async {
                match bg_query.as_mut() {
                    Some(j) => j.await,
                    None => std::future::pending().await,
                }
            } => {
                bg_query = None;
                let (rgb, typed) = res.unwrap_or((None, vec![]));
                if let Some(rgb @ [r, g, b]) = rgb {
                    let h = host.clone();
                    // {dark, r, g, b}: themes pick a flavor and blend local backgrounds (SPEC §6.3.2)
                    let ev = serde_json::json!({ "dark": is_dark(rgb), "r": r, "g": g, "b": b });
                    tokio::task::spawn_local(async move {
                        h.emit_json("ui/background", ev).await;
                    });
                }
                if !typed.is_empty() {
                    replay_keys(&mut app, &typed);
                    dirty = true;
                }
                events = Some(EventStream::new());
            }
            Some(cmd) = ui_rx.recv() => {
                last_activity = Instant::now();
                gc_done = false;
                app.handle_cmd(cmd);
                while let Ok(c) = ui_rx.try_recv() {
                    app.handle_cmd(c);
                }
                dirty = true;
            }
            Some(msg) = app_rx.recv() => {
                match msg {
                    AppMsg::SetEditor(text) => app.editor.set_text(&text),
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
    // plugins' exit hooks get up to 2s each during app/shutdown; leave them room
    let _ = tokio::time::timeout(Duration::from_secs(4), async move { h2.shutdown().await }).await;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::parse_osc11;
    use crossterm::event::{KeyCode, KeyModifiers};

    #[test]
    fn decode_typed_keys() {
        // "hi", Left, Ctrl+Right, Alt+b, Delete, Ctrl+a, Enter
        let ks = super::decode_keys(b"hi\x1b[D\x1b[1;5C\x1bb\x1b[3~\x01\r");
        let got: Vec<(KeyCode, KeyModifiers)> = ks.iter().map(|k| (k.code, k.modifiers)).collect();
        assert_eq!(
            got,
            vec![
                (KeyCode::Char('h'), KeyModifiers::NONE),
                (KeyCode::Char('i'), KeyModifiers::NONE),
                (KeyCode::Left, KeyModifiers::NONE),
                (KeyCode::Right, KeyModifiers::CONTROL),
                (KeyCode::Char('b'), KeyModifiers::ALT),
                (KeyCode::Delete, KeyModifiers::NONE),
                (KeyCode::Char('a'), KeyModifiers::CONTROL),
                (KeyCode::Enter, KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn typed_bytes_survive_the_query() {
        let buf = b"go\x1b]11;rgb:0000/0000/0000\x1b\\\r\x1b[?62;22c";
        assert_eq!(super::strip_replies(buf), b"go\r");
    }

    #[test]
    fn osc11_luminance() {
        assert_eq!(parse_osc11("\x1b]11;rgb:1c1c/1c1c/1c1c\x1b\\\x1b[?62;c"), Some([28, 28, 28]));
        assert!(super::is_dark([28, 28, 28]));
        assert_eq!(parse_osc11("\x1b]11;rgb:ffff/ffff/f0f0\x07"), Some([255, 255, 240]));
        assert!(!super::is_dark([255, 255, 240]));
        assert_eq!(parse_osc11("\x1b]11;rgb:fa/fa/fa\x07"), Some([250, 250, 250]));
        assert_eq!(parse_osc11("\x1b[?1;2c"), None, "DA1 only: terminal has no OSC 11");
    }
}
