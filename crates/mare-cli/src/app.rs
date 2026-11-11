//! Interactive TUI frontend. Owns the terminal, the transcript blocks, widgets, status bar,
//! editor and modals; plugins drive it through `mare.ui` commands.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use mare_tui::tty::{self, Event, KeyCode, KeyEvent, KeyEventKind, Modifiers};
use tokio::sync::{mpsc, oneshot};

use mare_host::{Host, HostOptions};
use mare_shared::style::*;
use mare_shared::ui::{BlockPatch, Node, SelectItem, SelectReply, SelectTab, UiCmd, UiShared};
use mare_tui::editor::{Editor, EditorAction, EditorRenderOpts};
use mare_tui::frame;
use mare_tui::keys::key_to_string;
use mare_tui::markdown::StreamingMarkdown;
use mare_tui::render::{STATIC_FRAME, render_node, spinner_glyph};
use mare_tui::term::Renderer;
use mare_tui::term_input::{decode_keys, is_dark};
#[cfg(unix)]
use mare_tui::term_input::{parse_osc11, strip_replies};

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
    /// lines already committed to scrollback while still streaming
    partial: usize,
    /// streaming commit pacing + the committed source position (SPEC §6.4.1)
    sc: mare_tui::stream::StreamCommit,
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

impl Block {
    /// A streaming answer's rows from row `skip` on: only the uncommitted part is built (the
    /// rows already in the scrollback aren't copied again every frame). Other blocks: the full
    /// render with the first `skip` rows dropped.
    fn render_from(&mut self, width: usize, theme: &Theme, frame: usize, skip: usize) -> Vec<Line> {
        if self.kind == "assistant"
            && self.node.is_none()
            && self.expanded.is_none()
            && let Some(md) = self.md.as_mut()
        {
            let inner = md.render_from(width.saturating_sub(2), theme, skip);
            let first = Span::styled("● ", theme.fg("MareAssistantMarker"));
            let rest = Span::raw("  ");
            return inner
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let fill = l.fill_bg;
                    let mut nl = l.prefixed(vec![if i == 0 && skip == 0 { first.clone() } else { rest.clone() }]);
                    nl.fill_bg = fill;
                    nl
                })
                .collect();
        }
        self.render(width, theme, frame, false).into_iter().skip(skip).collect()
    }
}

/// `/show-thinking`: render thinking blocks in full instead of folded (set via `mare.ui.flag`).
static SHOW_THINKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long a notification card stays.
const NOTICE_LIFE: Duration = Duration::from_secs(6);
/// How long after startup the first-launch hint's card takes in the next notice.
const STARTUP_MERGE: Duration = Duration::from_secs(3);
/// Two Ctrl+C presses within this window exit (SPEC §6.8.1: pi, Kimi, jcode, Claude Code).
const QUIT_WINDOW: Duration = Duration::from_secs(2);
const QUIT_HINT: &str = "Press Ctrl+C again to exit";
const STOP_HINT: &str = "stopping… (Ctrl+C again to force)";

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

struct TranscriptCache {
    width: usize,
    /// blocks rendered into `prefix`
    blocks: usize,
    prefix: Vec<Line>,
}

#[derive(Default)]
struct TranscriptSearch {
    query: String,
    typing: bool,
    matches: Vec<usize>,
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
        /// extra action keys (`mare.ui.select{keys=…}`)
        keys: Vec<(char, String)>,
        /// explanatory lines above the options (`mare.ui.select{body=…}`)
        body: Vec<String>,
        /// `/` pressed (or typing): the border turns to the search color
        searching: bool,
        /// vim-style keys while not searching (`mare.ui.select{vim=true}`)
        vim: bool,
        /// pending count prefix for j/k (vim)
        count: usize,
        /// told the highlighted (tab, item) when it changes (lazily loaded previews)
        highlight: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
        last_hl: Option<(usize, usize)>,
        reply: Option<oneshot::Sender<Option<SelectReply>>>,
        /// names it for `UiCmd::SelectUpdate` (0: none)
        token: u64,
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
    /// the `ui/caps` waterfall's result (plugins may add or override capabilities)
    Caps(serde_json::Value),
    /// a held commit came back from `ui/commit:before` (None: keep the original lines)
    CommitReady(u64, Option<Vec<String>>),
    /// Trust and startup session work completed: prompts may be sent.
    StartupReady,
    StartupFailed(String, StartupFailure),
    /// What blocked startup was fixed (a session was started or loaded, or a reload succeeded):
    /// the block lifts (nothing is sent on its own).
    StartupRecovered,
    /// sub-agents waiting for an approval behind the open one (approvals.rs)
    PendingApprovals(Vec<String>),
}

/// Why startup was blocked, which decides what lifts the block: a `-c` / `--resume` that found
/// no session lifts with a new or loaded session (`/new`, `/resume`), a failed trust / project
/// configuration with a successful `/reload`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFailure {
    Trust,
    Resume,
}

/// Listen for what lifts a startup block (see [`StartupFailure`]): sends
/// [`AppMsg::StartupRecovered`]. Returns the listener ids (removed once recovered).
fn watch_startup_recovery(
    host: &Arc<Host>,
    tx: mpsc::UnboundedSender<AppMsg>,
    kind: StartupFailure,
) -> mlua::Result<Vec<u64>> {
    let root = mare_kernel::root_ctx(&host.kernel)?;
    let root_id = root.borrow::<mare_kernel::Ctx>()?.id;
    let events: &[&str] = match kind {
        StartupFailure::Resume => &["session/new", "session/loaded"],
        StartupFailure::Trust => &["reload/done"],
    };
    let mut ids = vec![];
    for &event in events {
        let tx = tx.clone();
        let reload = event == "reload/done";
        let f = host.lua().create_function(move |_, args: mlua::MultiValue| {
            // a reload with notices (a package, plugin or hook failed) leaves the block in place
            let clean = !reload
                || match args.into_iter().next() {
                    Some(mlua::Value::Table(t)) => {
                        t.get::<Option<mlua::Table>>("notices").ok().flatten().is_none_or(|n| n.raw_len() == 0)
                    }
                    _ => true,
                };
            if clean {
                let _ = tx.send(AppMsg::StartupRecovered);
            }
            Ok(())
        })?;
        ids.push(host.kernel.on(root_id, event, f, -1000)?);
    }
    Ok(ids)
}

/// Lines waiting for `ui/commit:before` before they go into scrollback (shown in the live area
/// meanwhile, committed in order).
struct HeldCommit {
    id: u64,
    lines: Vec<Line>,
    ready: Option<Vec<Line>>,
}

struct App {
    /// the info overlay's last scroll position with its last line on screen (set when drawn),
    /// so scrolling past the end doesn't pile up key presses to come back
    info_scroll_max: usize,
    /// commits held for `ui/commit:before` (SPEC §6.4.1 extension points)
    held: std::collections::VecDeque<HeldCommit>,
    held_seq: u64,
    host: Arc<Host>,
    ui: Arc<UiShared>,
    blocks: Vec<Block>,
    committed: usize,
    widgets: BTreeMap<(String, i64, String), Node>,
    status: BTreeMap<(String, i64, String), Node>,
    working: Option<(String, Option<String>, Instant)>,
    /// sub-agent approvals waiting their turn: one line above the status bar (approvals.rs)
    pending_approvals: crate::approvals::PendingApprovals,
    /// notification cards (newest last), auto-dismissed (SPEC §6.3.1)
    notices: Vec<(String, String, Instant)>,
    /// the first-launch terminal hint (Windows), while its card can still take in the next
    /// startup notice: one first-run card, not a stack that pushes the conversation up
    startup_card: Option<String>,
    /// the first notice of the startup (the first-run card) and when the app started
    first_card: Option<String>,
    started_at: Instant,
    editor: Editor,
    /// Trust and `app/ready` haven't finished yet: no prompt is sent (SPEC §3.3, pi
    /// `handleStartupSubmit`: the text stays in the input box).
    starting: bool,
    /// the command-line prompt (`mare "…"`), sent once startup is ready; put back into the
    /// input box when startup is blocked
    startup_prompt: Option<String>,
    startup_error: Option<String>,
    /// listeners waiting for what lifts a startup block ([`watch_startup_recovery`])
    startup_watch: Vec<u64>,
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
    /// Esc / Ctrl+C interrupted running work: until it has stopped (the working line is gone and
    /// no process tree is still being stopped) another Ctrl+C forces the stop (SPEC §6.8.1 row 4)
    interrupted: Option<Instant>,
    /// inside tmux (Ctrl+B is its prefix: SPEC §6.8.1 row 4b)
    in_tmux: bool,
    quit: bool,
    /// set by `ui.exit_guard(true)` (the jobs plugin while background jobs run): a user's exit
    /// asks through `app/exit_requested` instead of quitting (SPEC §8.1)
    exit_guard: bool,
    /// Ctrl+O: compact vs expanded tool output / thinking for everything still on screen
    expand_all: bool,
    /// Ctrl+Z: the loop hands the terminal back and stops the process (SIGTSTP)
    suspend_requested: bool,
    /// Ctrl+T transcript open (top line index)
    transcript: Option<usize>,
    /// why the transcript opened, when Ctrl+O opened it (its header line)
    transcript_hint: Option<String>,
    /// the transcript's last drawn rows (diffed against the next frame) and their width
    tframe: Vec<String>,
    tframe_width: usize,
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
    /// Ctrl+T: rendered prefix (committed blocks, which can't change) cached while the overlay is
    /// open; only the live suffix is re-rendered per frame (jcode `ui_prepare.rs` reuse)
    tcache: Option<TranscriptCache>,
    /// Ctrl+T search: query, whether it's being typed, matching line indexes
    tsearch: Option<TranscriptSearch>,
    /// key-conflict table (built-in + `key_conflicts` from init.lua; SPEC §5.1)
    conflict_table: Vec<mare_tui::keyconflict::Entry>,
    /// pastes without bracketed-paste markers / the stray Enter after one (SPEC §8.1 part two)
    burst: mare_tui::paste::PasteBurst,
    /// burst detection only where pastes may arrive unbracketed: on by default on Windows, whose
    /// legacy console has no bracketed paste (SPEC: bracketed paste first; `paste_burst` overrides)
    burst_enabled: bool,
    paste_guard: mare_tui::paste::PasteGuard,
    /// resize reflow: debounce state, per-terminal row cap (SPEC §6.4.1)
    reflow: mare_tui::reflow::ReflowState,
    reflow_cap: usize,
    /// how long the oldest finished block has waited for its pictures (SPEC §6.5.1)
    image_hold: mare_tui::image_hold::Hold,
    /// cells kept free at the end of each row under tmux / screen (their own width tables, SPEC
    /// §8.1): the layout width is the terminal width minus this
    margin: usize,
    theme_cache: std::cell::RefCell<Option<(u64, Arc<Theme>)>>,
    /// `mare.o.reduce_motion` (SPEC §6.5): spinners draw a static marker, frames don't animate
    reduce_motion: bool,
    /// results of the Lua shell components (key hints, select frame, confirm dialog), each kept
    /// with the input it was computed for: Lua runs again only when that input changes
    hints_cache: std::cell::RefCell<Option<(String, Option<Line>)>>,
    frame_cache: std::cell::RefCell<Option<(String, Option<SelectFrame>)>>,
    confirm_cache: std::cell::RefCell<Option<(String, Option<Vec<Line>>)>>,
    /// select mode (SPEC §6.5): mouse reporting on, a drag in the live area selects text and
    /// releasing copies it through the clipboard primitive (OSC 52 included)
    select: Option<Selection>,
    /// the last drawn live area and its screen top (1-based), kept only in select mode
    sel_live: Vec<Line>,
    sel_top: usize,
}

/// A live-area text selection in progress: (live row, column) of the press and of the pointer.
#[derive(Clone, Copy, Debug, Default)]
struct Selection {
    anchor: Option<(usize, usize)>,
    head: Option<(usize, usize)>,
}

impl Selection {
    /// The selected range, start before end (row-major), when something is selected.
    fn range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = (self.anchor?, self.head?);
        Some(if a <= b { (a, b) } else { (b, a) })
    }
}

/// Columns `[c0, c1)` of `row` within a selection from `start` to `end` (inclusive end column).
fn sel_cols(row: usize, start: (usize, usize), end: (usize, usize), width: usize) -> (usize, usize) {
    let c0 = if row == start.0 { start.1 } else { 0 };
    let c1 = if row == end.0 { end.1 + 1 } else { width };
    (c0, c1.max(c0))
}

/// The selected text of `live` (rows joined by newlines, trailing blanks trimmed).
fn selection_text(live: &[Line], start: (usize, usize), end: (usize, usize), width: usize) -> String {
    let mut out = vec![];
    for (row, line) in live.iter().enumerate().take(end.0 + 1).skip(start.0) {
        let (c0, c1) = sel_cols(row, start, end, width);
        out.push(slice_cells(line, c0, c1).plain().trim_end().to_string());
    }
    out.join("\n")
}

/// `live` with the selection drawn in reverse video.
fn highlight_selection(live: &mut [Line], start: (usize, usize), end: (usize, usize), width: usize) {
    for (row, slot) in live.iter_mut().enumerate().take(end.0 + 1).skip(start.0) {
        let (c0, c1) = sel_cols(row, start, end, width);
        let line = &*slot;
        let mut out = slice_cells(line, 0, c0);
        let mut mid = slice_cells(line, c0, c1.min(width));
        for sp in &mut mid.spans {
            sp.style = sp.style.reverse();
        }
        out.spans.extend(mid.spans);
        out.spans.extend(slice_cells(line, c1, line.width().max(c1)).spans);
        out.fill_bg = line.fill_bg;
        *slot = out;
    }
}

/// A list overlay's frame as described by `mare.ui.Select:frame` (the core adds rows, search
/// text and the count).
#[derive(Clone)]
struct SelectFrame {
    title: Vec<Span>,
    border: String,
    search: Vec<Span>,
    cursor: Vec<Span>,
    empty: Line,
    footer_style: String,
    preview_title: Vec<Span>,
    preview_border: String,
}

/// The value cached for `key`, or `make()`'s (cached too, a failure included, so a broken
/// component costs one call per input change, not one per frame).
fn cached<T: Clone>(
    cell: &std::cell::RefCell<Option<(String, Option<T>)>>,
    key: String,
    make: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if let Some((k, v)) = cell.borrow().as_ref()
        && *k == key
    {
        return v.clone();
    }
    let v = make();
    *cell.borrow_mut() = Some((key, v));
    cell.borrow().as_ref().and_then(|(_, v)| v.clone())
}

/// The spans of a one-line node (a Line or Span from Lua).
fn node_spans(n: Node) -> Vec<Span> {
    match n {
        Node::Line(l) => l.spans,
        Node::Paragraph { line, .. } => line.spans,
        Node::Lines(items) => items.into_iter().flat_map(node_spans).collect(),
        _ => vec![],
    }
}

fn history_path() -> std::path::PathBuf {
    mare_shared::paths::state_dir().join("history.jsonl")
}

/// Input that is no message for the model: a slash command (the commands plugin's test: a
/// leading `/` whose first word has no further `/`, so `/usr/bin/env …` stays a prompt) or `!cmd`.
fn is_command_or_shell(text: &str) -> bool {
    text.starts_with('!')
        || text.strip_prefix('/').is_some_and(|rest| !rest.split_whitespace().next().unwrap_or("").contains('/'))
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
    /// The shared theme, cloned once per change instead of once per frame (its ~100 named styles
    /// were a per-frame allocation cost): reused while [`mare_shared::style::theme_gen`] holds.
    fn theme(&self) -> Arc<Theme> {
        let generation = mare_shared::style::theme_gen();
        if let Some((g, t)) = self.theme_cache.borrow().as_ref()
            && *g == generation
        {
            return t.clone();
        }
        let mut t = self.ui.theme.read().unwrap().clone();
        if self.renderer.color == ColorMode::NoColor {
            // NO_COLOR (SPEC §6.5): a selected row is reverse video, not a background
            let sel = t.style("MareSelection");
            t.set_style("MareSelection", sel.bold().reverse());
        }
        let t = Arc::new(t);
        *self.theme_cache.borrow_mut() = Some((generation, t.clone()));
        t
    }

    fn leave_select_mode(&mut self) {
        self.select = None;
        self.sel_live.clear();
        mare_tui::modes::set_mouse(false);
    }

    /// A mouse event in select mode: press anchors, drag extends, release copies the selection
    /// through the clipboard primitive (native / tmux / OSC 52, SPEC §6.5.2) and leaves the mode.
    fn handle_mouse(&mut self, m: tty::MouseEvent) {
        use tty::{MouseButton, MouseEventKind};
        let Some(sel) = self.select.as_mut() else { return };
        // screen row (0-based) → live-area row
        let top = self.sel_top.max(1) - 1;
        let Some(row) = (m.row as usize).checked_sub(top) else { return };
        let row = row.min(self.sel_live.len().saturating_sub(1));
        let pos = (row, m.column as usize);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                sel.anchor = Some(pos);
                sel.head = Some(pos);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if sel.anchor.is_some() {
                    sel.head = Some(pos);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if sel.anchor.is_none() {
                    return;
                }
                sel.head = Some(pos);
                self.copy_selection();
            }
            _ => {}
        }
    }

    /// Copy the live-area selection, if there is one, and leave select mode (mouse release, or
    /// Ctrl+C while selecting — SPEC §6.8.1, jcode input.rs). `false` when nothing was selected.
    fn copy_selection(&mut self) -> bool {
        let Some((a, b)) = self.select.and_then(|s| s.range()) else { return false };
        let text = selection_text(&self.sel_live, a, b, self.width);
        self.leave_select_mode();
        if text.trim().is_empty() {
            return true;
        }
        let bytes = text.len();
        let (msg, level) = match mare_binding::clipboard::copy(&text, &self.ui) {
            // OSC 52 can't confirm the terminal accepted it (SPEC §6.5.2: report honestly)
            Ok(mare_binding::clipboard::Method::Osc52) => {
                ("Selection sent to the terminal clipboard (if the terminal allows it)".to_string(), "info")
            }
            Ok(m) => (format!("Copied the selection ({} chars, {})", text.chars().count(), m.name()), "success"),
            Err(e) => (format!("Copy failed: {e}"), "error"),
        };
        self.push_notice((msg, level.into(), Instant::now()));
        self.emit("copy/done", serde_json::json!({ "bytes": bytes, "target": "selection" }));
        true
    }

    /// Call a Lua shell component: `mare.ui.<comp>:<method>(args…)` (SPEC §6.3.1: the key hint
    /// line, tabs, select / confirm popups are Lua components; Lua describes, the core draws).
    /// `None` when it's missing or fails (logged): the caller draws its built-in default.
    fn lua_component(&self, comp: &str, method: &str, args: &[serde_json::Value]) -> Option<mlua::Value> {
        let lua = self.host.lua();
        let call = || -> mlua::Result<mlua::Value> {
            let ui: mlua::Table = lua.globals().get::<mlua::Table>("mare")?.get("ui")?;
            let c: mlua::Table = ui.get(comp)?;
            let f: mlua::Function = c.get(method)?;
            let mut a = mlua::MultiValue::new();
            a.push_back(mlua::Value::Table(c));
            for v in args {
                a.push_back(mare_shared::lua::json_to_lua(lua, v)?);
            }
            f.call(a)
        };
        match call() {
            Ok(v) if !v.is_nil() => Some(v),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("mare.ui.{comp}:{method}: {e}");
                None
            }
        }
    }

    /// The status bar's key hints through `mare.ui.KeyHints:render`.
    fn hints_line(&self, hints: &[(String, String)], theme: &Theme) -> Option<Line> {
        let key = format!("{}|{hints:?}", mare_shared::style::theme_gen());
        cached(&self.hints_cache, key, || {
            let list: Vec<serde_json::Value> =
                hints.iter().map(|(k, d)| serde_json::json!({ "key": k, "desc": d })).collect();
            let v = self.lua_component("KeyHints", "render", &[serde_json::Value::Array(list)])?;
            mare_binding::ui::node_from(theme, v).ok().map(|n| Line::new(node_spans(n)))
        })
    }

    /// A list overlay's frame through `mare.ui.Select:frame` (built-in default without it).
    fn select_frame(&self, title: &str, tabs: &[String], tab: usize, searching: bool, theme: &Theme) -> SelectFrame {
        let key = format!("{}|{title}|{tabs:?}|{tab}|{searching}", mare_shared::style::theme_gen());
        let lua = cached(&self.frame_cache, key, || {
            let s = serde_json::json!({ "title": title, "tabs": tabs, "tab": tab + 1, "searching": searching });
            let mlua::Value::Table(t) = self.lua_component("Select", "frame", &[s])? else { return None };
            let spans = |k: &str| {
                t.get::<mlua::Value>(k).ok().and_then(|v| mare_binding::ui::node_from(theme, v).ok()).map(node_spans)
            };
            let style = |k: &str, d: &str| t.get::<Option<String>>(k).ok().flatten().unwrap_or_else(|| d.into());
            Some(SelectFrame {
                title: spans("title").unwrap_or_default(),
                border: style("border", "MareBorderActive"),
                search: spans("search").unwrap_or_default(),
                cursor: spans("cursor").unwrap_or_default(),
                empty: Line::new(spans("empty").unwrap_or_default()),
                footer_style: style("footer_style", "MareDim"),
                preview_title: spans("preview_title").unwrap_or_default(),
                preview_border: style("preview_border", "MareBorder"),
            })
        });
        lua.unwrap_or_else(|| {
            // built-in default (the same look as the Lua component's)
            let title = if tabs.len() > 1 {
                let mut t = vec![];
                for (i, name) in tabs.iter().enumerate() {
                    if i > 0 {
                        t.push(Span::styled(" │ ", theme.style("MareBorder")));
                    }
                    let st = if i == tab { theme.style("MareTitle") } else { theme.style("MareDim") };
                    t.push(Span::styled(name.clone(), st));
                }
                if !title.is_empty() {
                    t.insert(0, Span::styled(format!("{title}  "), theme.style("MareMuted")));
                }
                t
            } else {
                vec![Span::styled(title.to_string(), theme.style("MareTitle"))]
            };
            SelectFrame {
                title,
                border: if searching { "MareBorderSearch" } else { "MareBorderActive" }.into(),
                search: vec![Span::styled("/ ", theme.style("MareBorderSearch"))],
                cursor: vec![Span::styled("▏", theme.style("MareBorderSearch"))],
                empty: Line::styled("(no matches)", theme.fg("MareDim")),
                footer_style: "MareDim".into(),
                preview_title: vec![Span::styled("Preview", theme.style("MareMuted"))],
                preview_border: "MareBorder".into(),
            }
        })
    }

    /// The confirm dialog's rows (`pop_w` wide) through `mare.ui.Confirm:render`.
    fn confirm_rows(
        &self,
        prompt: &str,
        yes: &str,
        no: &str,
        selected: usize,
        pop_w: usize,
        theme: &Theme,
    ) -> Option<Vec<Line>> {
        let key = format!("{}|{pop_w}|{selected}|{prompt}|{yes}|{no}", mare_shared::style::theme_gen());
        cached(&self.confirm_cache, key, || {
            let c = serde_json::json!({
                "prompt": prompt, "yes": yes, "no": no, "selected": selected.min(1) + 1, "width": pop_w,
            });
            let v = self.lua_component("Confirm", "render", &[c])?;
            let node = mare_binding::ui::node_from(theme, v).ok()?;
            Some(render_node(&node, pop_w, theme, STATIC_FRAME))
        })
    }

    /// The animation frame to draw ([`STATIC_FRAME`] under `reduce_motion`).
    fn anim_frame(&self) -> usize {
        if self.reduce_motion { STATIC_FRAME } else { self.frame }
    }

    /// A notice that disappears after `life` (shorter than the usual 6 s), e.g. the exit hint
    /// that lasts as long as its 2 s window.
    fn push_notice_for(&mut self, text: &str, level: &str, life: Duration) {
        let now = Instant::now();
        let at = now.checked_sub(NOTICE_LIFE.saturating_sub(life)).unwrap_or(now);
        self.push_notice((text.into(), level.into(), at));
    }

    fn push_notice(&mut self, n: (String, String, Instant)) {
        let mut n = n;
        // the first notice of the startup (the permissions intro) joins the first-launch
        // terminal hint's card instead of stacking a second one
        if let Some(hint) = self.startup_card.take()
            && n.1 != "error"
            && let Some(pos) = self.notices.iter().position(|(t, _, at)| *t == hint && at.elapsed() < STARTUP_MERGE)
        {
            let (_, level, _) = self.notices.remove(pos);
            n.0 = format!("{}\n{hint}", n.0);
            if level == "warning" {
                n.1 = level;
            }
            self.first_card = Some(n.0.clone());
        } else if self.started_at.elapsed() < STARTUP_MERGE && self.first_card.is_none() && n.1 != "error" {
            self.first_card = Some(n.0.clone());
        }
        // same text again: refresh instead of stacking a duplicate card
        self.notices.retain(|(t, _, _)| *t != n.0);
        self.notices.push(n);
        if self.notices.len() > 4 {
            self.notices.remove(0);
        }
    }

    fn animating(&self) -> bool {
        self.working.is_some()
            || self.stopping()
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
                    sc: Default::default(),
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
                // SPEC §6.5: spinners hold still (static marker), no animation frames
                "reduce_motion" => self.reduce_motion = value,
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
                    sc: Default::default(),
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
            UiCmd::Select {
                title,
                mut items,
                selected,
                filter,
                mut tabs,
                tab,
                kind,
                keys,
                body,
                vim,
                highlight,
                reply,
                token,
            } => {
                // a search given up front is a search: the first Esc clears it
                let searching = !filter.is_empty();
                // with an initial filter, start at the best match
                let mut selected = if filter.is_empty() { selected } else { 0 };
                let tab = tab.min(tabs.len().saturating_sub(1));
                if let Some(t) = tabs.get_mut(tab) {
                    items = std::mem::take(&mut t.items);
                    selected = t.selected;
                }
                // never start on a group heading
                selected = skip_headers(&items, &filter_items(&items, &filter), selected, true);
                self.modal = Some(Modal::Select {
                    title,
                    items,
                    filter,
                    selected,
                    tabs,
                    tab,
                    kind,
                    keys,
                    body,
                    searching,
                    vim,
                    count: 0,
                    highlight,
                    last_hl: None,
                    reply: Some(reply),
                    token,
                });
                self.notify_highlight();
            }
            UiCmd::SelectUpdate { token, items: new, tabs: new_tabs } => {
                if let Some(Modal::Select { token: t, items, filter, selected, tabs, tab, last_hl, .. }) =
                    self.modal.as_mut()
                    && *t == token
                    && token != 0
                {
                    crate::select_update::apply(items, selected, tabs, *tab, filter, new, new_tabs);
                    *last_hl = None;
                    self.notify_highlight();
                }
            }
            UiCmd::SelectPreview { tab: t, index, node } => {
                if let Some(Modal::Select { items, tabs, tab, .. }) = self.modal.as_mut() {
                    let list = if t == *tab { Some(items) } else { tabs.get_mut(t).map(|x| &mut x.items) };
                    if let Some(it) = list.and_then(|l| l.get_mut(index)) {
                        it.preview = Some(node);
                    }
                }
            }
            UiCmd::Input { title, placeholder, secret, reply } => {
                self.modal =
                    Some(Modal::Input { title, editor: Editor::new(), secret, placeholder, reply: Some(reply) });
            }
            UiCmd::Overlay { title, node } => {
                self.info_scroll_max = usize::MAX;
                self.modal = Some(Modal::Info { title, node, scroll: 0 })
            }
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
            UiCmd::SetEditor { text, keep_draft, prepend } => {
                if prepend {
                    crate::not_sent::restore(&mut self.editor, &text);
                } else if keep_draft && !self.editor.is_empty() {
                    // the draft wins; say where the message text would have gone
                    if !text.is_empty() {
                        self.push_notice((
                            "Kept your draft (the message text was not put in the input)".into(),
                            "info".into(),
                            Instant::now(),
                        ));
                    }
                } else {
                    self.editor.set_text(&text)
                }
            }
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
            UiCmd::Exit => self.request_quit(),
            UiCmd::ExitForce => self.quit = true,
            UiCmd::ExitGuard { on } => self.exit_guard = on,
            UiCmd::Title { text } => {
                // OSC 2 from the write exit: the text is cleaned as a label (SPEC §6.5)
                mare_tui::out::title(&text);
            }
            UiCmd::NotifyOs { text, protocol, bell } => {
                // Windows: a terminal that can't show OSC notifications (legacy conhost, anything
                // but Windows Terminal) gets a native balloon/toast instead; "native" forces it
                if native_notification(&protocol) && mare_binding::platform::notify_native("mare", &text) {
                    return;
                }
                // OSC 9 / 777 / 99 with tmux & screen passthrough; BEL as a fallback nudge
                mare_tui::out::notify("mare", &text, &protocol, bell);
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

    /// A user asked to leave (quit keys, `/exit`): with an exit guard set, its owner decides
    /// (`app/exit_requested` → `ui.exit{force=true}` once confirmed); signals and a closed
    /// terminal never ask.
    fn request_quit(&mut self) {
        if self.exit_guard {
            self.emit("app/exit_requested", serde_json::json!({}));
        } else {
            self.quit = true;
        }
    }

    /// Esc / Ctrl+C: tell the plugins (`key/interrupt`); interrupting running work starts the
    /// "stopping" phase in which another Ctrl+C forces the stop.
    fn interrupt(&mut self) {
        if self.working.is_some() {
            self.interrupted = Some(Instant::now());
        }
        // double-Esc opens the /undo picker only with an empty input (Codex app_backtrack.rs:150)
        self.emit("key/interrupt", serde_json::json!({ "editor_empty": self.editor.is_empty() }));
    }

    /// SPEC §6.8.1 row 4b (Kimi `shell-run.ts` "ctrl+b to run in background"): under a running
    /// shell command, the key that moves it to the background. Inside tmux Ctrl+B is the prefix:
    /// tmux passes it on only when pressed twice (prefix, prefix), so the hint says so and names
    /// the conflict.
    fn background_hint(&self, label: &str) -> Option<String> {
        if !matches!(label, "Running bash" | "Running powershell") {
            return None;
        }
        let mut keys: Vec<&String> = self.keymap.iter().filter(|(_, a)| *a == "background").map(|(k, _)| k).collect();
        keys.sort();
        let key = keys.first()?;
        Some(if self.in_tmux && key.as_str() == "ctrl+b" {
            "ctrl+b ctrl+b to run in background (tmux prefix)".into()
        } else {
            format!("{key} to run in background")
        })
    }

    /// The interrupted work hasn't stopped yet (SPEC §6.8.1 row 4): its working line is still
    /// up, or a process tree is still being stopped.
    fn stopping(&self) -> bool {
        self.interrupted.is_some() && (self.working.is_some() || mare_binding::stopping::active())
    }

    /// Ctrl+C on a draft (SPEC §6.8.1 row 2, Kimi editor-keyboard.ts, jcode's recoverable clear):
    /// the draft goes into the history first and the editor's undo (Ctrl+_) brings it back.
    fn clear_draft(&mut self) {
        let text = self.editor.text();
        // a bare `!` / `!!` (shell mode, nothing typed) is no entry worth keeping
        if !matches!(text.trim(), "" | "!" | "!!") && self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.editor.clear_undoable();
    }

    fn submit(&mut self, text: String) {
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.completion = None;
        // a completion request still on its way is for the text just sent: it must not reopen
        // the menu over the empty input (where Esc would only close it, SPEC §6.8.1 row 7)
        self.completion_seq += 1;
        let images = self.take_images(&text);
        self.dispatch(text, images);
    }

    /// Ctrl+S / Alt+Enter: `event` (`input/steer` or `input/follow-up`) with the input and its
    /// images; a slash command or a `!cmd` goes through [`Self::submit`] like Enter instead.
    fn send_special(&mut self, event: &'static str) {
        let text = self.editor.text();
        self.editor.clear();
        if is_command_or_shell(&text) {
            return self.submit(text);
        }
        if text.trim().is_empty() || self.refused_during_startup(&text) {
            return;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            append_history(&text);
        }
        self.hist_idx = None;
        self.completion = None;
        self.completion_seq += 1;
        let images = self.take_images(&text);
        self.emit(event, serde_json::json!({ "text": text, "images": images }));
    }

    /// While startup is in progress or blocked, Enter sends nothing and keeps nothing for later
    /// (SPEC §3.3; pi `interactive-mode.ts` `handleStartupSubmit`): like every refused prompt,
    /// "not sent: <reason>" in the transcript (a card while startup still sets the transcript
    /// up) and the text back in the input box ([`crate::not_sent`]). A blocked startup never
    /// traps the input: slash commands (/new, /resume, /reload, /quit, …) still run. True when
    /// `text` was refused.
    fn refused_during_startup(&mut self, text: &str) -> bool {
        let reason = match &self.startup_error {
            Some(_) if text.trim_start().starts_with('/') => return false,
            Some(error) => format!("startup is blocked: {error} — /new, /resume or /reload can fix it"),
            None if self.starting => "startup is still in progress — press Enter once it's ready".into(),
            None => return false,
        };
        crate::not_sent::restore(&mut self.editor, text);
        if self.starting {
            // the transcript is still being set up (a resumed session replaces it): a card
            self.push_notice((format!("not sent: {reason}"), "warning".into(), Instant::now()));
        } else {
            let node = crate::not_sent::notice(&self.ui.theme.read().unwrap(), &reason);
            self.handle_cmd(UiCmd::Print { node });
        }
        true
    }

    /// The command-line prompt: sent once startup is ready, in the input box when it's blocked.
    fn startup_prompt(&mut self, prompt: String) {
        if self.starting || self.startup_error.is_some() {
            self.startup_prompt = Some(prompt);
        } else {
            self.dispatch(prompt, Vec::new());
        }
    }

    fn dispatch(&mut self, text: String, images: Vec<serde_json::Value>) {
        let h = self.host.clone();
        tokio::task::spawn_local(async move { h.submit_with(&text, images).await });
    }

    /// Startup is ready: prompts may be sent (the command-line prompt goes now).
    fn startup_ready(&mut self) {
        self.starting = false;
        if let Some(prompt) = self.startup_prompt.take() {
            self.dispatch(prompt, Vec::new());
        }
    }

    /// Startup failed: prompts are refused (slash commands still run) until what failed is
    /// fixed; the command-line prompt goes into the input box instead of being sent.
    fn startup_failed(&mut self, error: String, kind: StartupFailure) {
        self.starting = false;
        self.startup_error = Some(error.clone());
        if let Some(prompt) = self.startup_prompt.take()
            && self.editor.text().trim().is_empty()
        {
            self.editor.set_text(&prompt);
        }
        self.push_notice((startup_blocked_notice(&error), "error".into(), Instant::now()));
        if self.startup_watch.is_empty() {
            match watch_startup_recovery(&self.host, self.app_tx.clone(), kind) {
                Ok(ids) => self.startup_watch = ids,
                Err(e) => tracing::warn!("startup recovery: {e}"),
            }
        }
    }

    /// The startup block lifted: prompts may be sent again; nothing is sent on its own.
    fn startup_recovered(&mut self) {
        for id in self.startup_watch.drain(..) {
            self.host.kernel.off(id);
        }
        if self.startup_error.take().is_some() {
            self.push_notice(("Startup unblocked".into(), "info".into(), Instant::now()));
        }
    }

    fn request_completion(&mut self, force: bool) {
        let Some((start, token)) = self.editor.current_token() else {
            self.completion = None;
            return;
        };
        let (row, _) = self.editor.cursor();
        // in shell mode the line starts after the `!` marks: a `/path` there is no command
        let start = if row == 0 { start + self.editor.shell_level() as usize } else { start };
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
            // Esc (SPEC §6.8.1): a completion menu only closes (row 7); `!` with nothing after it
            // leaves shell mode (row 8, pi interactive-mode.ts onEscape); otherwise the plugins
            // decide — interrupt the running work, or the double-Esc /undo picker when idle
            "interrupt" => {
                if self.completion.is_some() {
                    self.completion = None;
                } else if self.working.is_none() && matches!(self.editor.raw_text().trim(), "!" | "!!") {
                    self.editor.clear();
                } else {
                    self.interrupt();
                }
            }
            "transcript" => self.transcript_overlay(),
            "toggle-expand" => {
                // the latest tool call / thinking is already in the scrollback, which an inline
                // UI can't redraw: show it in the Ctrl+T transcript instead (expanded, scrolled
                // to it; Codex reads full output in its Ctrl+T overlay). SPEC §6.8
                let latest = self.blocks.iter().rposition(|b| b.kind == "tool" || b.kind == "thinking");
                if let Some(i) = latest
                    && i < self.committed.min(self.blocks.len())
                {
                    self.transcript_at(i);
                    return true;
                }
                // Ctrl+O: one switch for the whole conversation — live blocks re-render now,
                // later blocks commit in the chosen form (Ctrl+T still opens the full transcript)
                self.expand_all = !self.expand_all;
                let mode = if self.expand_all { "expanded" } else { "compact" };
                self.push_notice((format!("Tool output: {mode}"), "info".into(), Instant::now()));
            }
            // Ctrl+C (SPEC §6.8.1): clear, then interrupt, then exit — a menu closes first (row 7),
            // a stop under way is forced (row 4), a draft is cleared (rows 2, 3, 11), running work
            // is interrupted (rows 3, 4, 8, 9), and only then two presses within 2 s exit (row 1;
            // with background jobs the exit guard asks first, row 10)
            "clear-or-quit" => {
                if self.completion.is_some() {
                    self.completion = None;
                } else if self.stopping() {
                    mare_binding::stopping::force();
                    self.push_notice(("Force-stopping (SIGKILL)".into(), "warning".into(), Instant::now()));
                } else if !self.editor.is_empty() {
                    self.clear_draft();
                } else if self.working.is_some() {
                    self.interrupt();
                } else if self.quit_armed.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
                    self.quit_armed = None;
                    self.request_quit();
                } else {
                    self.quit_armed = Some(Instant::now());
                    self.push_notice_for(QUIT_HINT, "info", QUIT_WINDOW);
                }
            }
            // Ctrl+D (SPEC §6.8.1): nothing with a menu open (row 7); with a draft the editor
            // deletes the character after the cursor (rows 2, 11); while working it never exits
            // (rows 3, 4, 9 — Codex exits here, mare doesn't); on an empty input it exits
            "quit-if-empty" => {
                if self.completion.is_some() {
                    return true;
                }
                if !self.editor.is_empty() {
                    return false;
                }
                if self.working.is_some() {
                    self.push_notice(("Ctrl+C to stop".into(), "info".into(), Instant::now()));
                } else {
                    self.request_quit();
                }
            }
            "quit" => self.request_quit(),
            "suspend" if cfg!(windows) => {
                self.push_notice(("Ctrl+Z (suspend) is not supported on Windows".into(), "info".into(), Instant::now()))
            }
            "suspend" => self.suspend_requested = true,
            // select mode (SPEC §6.5): the mouse selects text in the live area, release copies
            "select-mode" => {
                if self.select.is_some() {
                    self.leave_select_mode();
                } else {
                    self.select = Some(Selection::default());
                    mare_tui::modes::set_mouse(true);
                }
            }
            "redraw" => {
                self.renderer.clear_screen();
                for b in &mut self.blocks[..self.committed] {
                    let _ = b;
                }
            }
            // Ctrl+S (steer: into the running turn) / Alt+Enter (follow-up): only a prompt goes to
            // the agent's queues; a slash command or a `!cmd` is no message for the model and
            // runs as Enter runs it; pasted images travel with either (SPEC §6.8)
            "steer" => self.send_special("input/steer"),
            "history-search" => self.history_search(),
            "follow-up" => self.send_special("input/follow-up"),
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
            // Ctrl+B: move the running foreground command to the background (`key/background`,
            // the tools plugin); with nothing running the key stays the editor's (cursor left)
            "background" if self.working.is_none() => return false,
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
            entries.iter().map(|h| SelectItem { label: h.replace('\n', " ⏎ "), ..Default::default() }).collect();
        let (tx, rx) = oneshot::channel();
        self.modal = Some(Modal::Select {
            title: "Search history (type to filter)".into(),
            items,
            filter: String::new(),
            selected: 0,
            tabs: vec![],
            tab: 0,
            kind: "list".into(),
            keys: vec![],
            body: vec![],
            searching: true,
            vim: false,
            count: 0,
            highlight: None,
            last_hl: None,
            reply: Some(tx),
            token: 0,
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
        let editor = crate::editor_cmd::program(&self.host);
        let path = std::env::temp_dir().join(format!("mare-input-{}.md", std::process::id()));
        if std::fs::write(&path, self.editor.raw_text()).is_err() {
            return;
        }
        self.renderer.erase();
        // every mode off and our kitty entry popped while the editor owns the terminal; an exit
        // signal meanwhile writes no resets (SPEC §8.1, jcode app/commands.rs)
        hand_off_terminal();
        let mut parts = editor.split_whitespace();
        let status = match parts.next() {
            Some(cmd) => std::process::Command::new(cmd).args(parts).arg(&path).status().ok(),
            None => None,
        };
        take_back_terminal();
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
        // pastes the terminal didn't bracket arrive as fast key streams: an Enter inside one is a
        // newline, not a submit (Codex paste_burst); the Enter Windows Terminal sends right after
        // a bracketed paste is dropped (jcode paste_guard)
        let now = Instant::now();
        let plain = !key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT);
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => {
                if self.paste_guard.swallow_enter(now) {
                    return;
                }
                if self.burst_enabled && self.modal.is_none() && self.burst.enter_is_newline(now) {
                    self.editor.insert_str("\n");
                    return;
                }
            }
            KeyCode::Char(_) if plain => {
                self.burst.on_char(now);
                self.paste_guard.clear();
            }
            _ => {
                self.burst.clear();
                self.paste_guard.clear();
            }
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        // select mode: Ctrl+C copies a selection (and does nothing else: no clear, no interrupt);
        // Esc leaves it; any other key leaves it and does what it does
        if self.select.is_some() {
            if key.code == KeyCode::Char('c') && key.modifiers == Modifiers::CONTROL && self.copy_selection() {
                return;
            }
            self.leave_select_mode();
            if key.code == KeyCode::Escape {
                return;
            }
        }
        let ks = key_to_string(&key);
        // which-key (Yazi): after a prefix of multi-key bindings (`ctrl+x` of `ctrl+x g`), the next
        // key completes the sequence; Esc or an unbound key cancels
        if let Some(p) = self.pending_prefix.take() {
            if key.code != KeyCode::Escape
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
        // queued messages (SPEC §6.8): ↑ selects one, Enter edits it in place (`queue_keys`)
        match mare_tui::queue_keys::route(
            self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed),
            self.ui.queued.load(std::sync::atomic::Ordering::Relaxed),
            self.editor.is_empty(),
            self.hist_idx.is_some(),
            self.completion.is_some(),
            &key,
        ) {
            mare_tui::queue_keys::Route::Pass => {}
            mare_tui::queue_keys::Route::LeaveThenPass => {
                self.ui.queue_mode.store(mare_tui::queue_keys::OFF, std::sync::atomic::Ordering::Relaxed);
                self.emit("input/queue-cancel", serde_json::json!({}));
            }
            mare_tui::queue_keys::Route::Emit { event, delta, mode } => {
                self.ui.queue_mode.store(mode, std::sync::atomic::Ordering::Relaxed);
                self.emit(event, delta.map_or_else(|| serde_json::json!({}), |d| serde_json::json!({ "delta": d })));
                return;
            }
        }
        if let Some(action) = self.keymap.get(&ks).cloned()
            && self.run_action(&action)
        {
            return;
        }
        // `?` on an empty input: all key bindings (Claude Code "? for shortcuts", lazygit menu)
        if self.editor.is_empty()
            && self.completion.is_none()
            && !(self.burst_enabled && self.burst.active(now))
            && key.code == KeyCode::Char('?')
            && !key.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT)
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
                self.editor.recall(&self.history[idx].clone(), true);
            }
            EditorAction::HistoryNext => {
                if let Some(i) = self.hist_idx {
                    if i + 1 < self.history.len() {
                        self.hist_idx = Some(i + 1);
                        self.editor.recall(&self.history[i + 1].clone(), false);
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
        self.handle_modal_key_inner(key);
        self.notify_highlight();
    }

    /// Tell a select's owner which item is highlighted now, when that changed (lazily loaded
    /// preview panes: `mare.ui.select{on_highlight=…}`).
    fn notify_highlight(&mut self) {
        if let Some(Modal::Select { items, filter, selected, tab, highlight: Some(h), last_hl, .. }) =
            self.modal.as_mut()
            && let Some(&i) = filter_items(items, filter).get(*selected)
            && !items[i].header
            && *last_hl != Some((*tab, i))
        {
            *last_hl = Some((*tab, i));
            let _ = h.send((*tab, i));
        }
    }

    fn handle_modal_key_inner(&mut self, key: KeyEvent) {
        let info_max = self.info_scroll_max;
        let Some(modal) = self.modal.as_mut() else { return };
        let mut close = false;
        let mut open_help = false;
        let mut help_choice: Option<Option<usize>> = None;
        match modal {
            Modal::Select { items, filter, selected, reply, tabs, tab, kind, searching, .. } if kind == "confirm" => {
                let answer = |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, i: Option<usize>| {
                    if let Some(r) = r.take() {
                        let _ = r.send(i.map(|index| SelectReply { index, tab: 0, key: None, filter: String::new() }));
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
                    KeyCode::Escape | KeyCode::Char('q') => {
                        answer(reply, None);
                        close = true;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                        answer(reply, None);
                        close = true;
                    }
                    _ => {}
                }
            }
            Modal::Select { items, filter, selected, reply, tabs, tab, searching, keys, vim, count, .. } => {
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
                let n = visible.len();
                // Ctrl+<letter> action keys are kept as control characters (`keys = {"ctrl+d"}`):
                // they work while typing a search too, so letters can always search
                let ctrl_char = match key.code {
                    KeyCode::Char(c) if key.modifiers.contains(Modifiers::CONTROL) && c.is_ascii_alphabetic() => {
                        Some(((c.to_ascii_lowercase() as u8) & 0x1f) as char)
                    }
                    _ => None,
                };
                // a count prefix (vim): digits while not searching
                let step = (*count).max(1);
                if !matches!(key.code, KeyCode::Char('0'..='9')) || *searching || !*vim {
                    *count = 0;
                }
                let reply_with =
                    |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, k: Option<char>| {
                        if let Some(r) = r.take() {
                            let pick = visible
                                .get(*selected)
                                .filter(|&&i| !items[i].header)
                                .map(|&index| SelectReply { index, tab: *tab, key: k, filter: filter.clone() });
                            let _ = r.send(pick);
                        }
                    };
                // moving lands on the next item that isn't a group heading
                let mv = |selected: &mut usize, to: usize, down: bool| {
                    *selected = skip_headers(items, &visible, to, down);
                };
                match key.code {
                    KeyCode::Escape if *searching && !filter.is_empty() => {
                        filter.clear();
                        *searching = false;
                        *selected = 0;
                    }
                    KeyCode::Escape => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    KeyCode::Enter => {
                        // Enter on a heading does nothing (and keeps the search)
                        if visible.get(*selected).is_some_and(|&i| items[i].header) {
                            return;
                        }
                        reply_with(reply, None);
                        close = true;
                    }
                    KeyCode::Char(_) if ctrl_char.is_some_and(|cc| keys.iter().any(|(k, _)| *k == cc)) => {
                        reply_with(reply, ctrl_char);
                        close = true;
                    }
                    // `keys = {"tab"}`: Tab is an action on the item (the model picker's
                    // parameters, SPEC §6.8), also while typing a filter
                    KeyCode::Tab if keys.iter().any(|(k, _)| *k == '\t') => {
                        reply_with(reply, Some('\t'));
                        close = true;
                    }
                    // an extra action key on the highlighted item (not while typing a filter)
                    KeyCode::Char(c)
                        if !*searching
                            && !key.modifiers.contains(Modifiers::CONTROL)
                            && keys.iter().any(|(k, _)| *k == c) =>
                    {
                        reply_with(reply, Some(c));
                        close = true;
                    }
                    KeyCode::Char(d @ '0'..='9') if *vim && !*searching && (d != '0' || *count > 0) => {
                        *count = (*count * 10 + d.to_digit(10).unwrap_or(0) as usize).min(9999);
                    }
                    KeyCode::Char('j') if *vim && !*searching => {
                        mv(selected, (*selected + step).min(n.saturating_sub(1)), true)
                    }
                    KeyCode::Char('k') if *vim && !*searching => mv(selected, selected.saturating_sub(step), false),
                    KeyCode::Char('g') if *vim && !*searching => mv(selected, 0, true),
                    KeyCode::Char('G') if *vim && !*searching => mv(selected, n.saturating_sub(1), false),
                    KeyCode::Char('l') if *vim && !*searching && n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::Char('h') if *vim && !*searching && n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
                    // ↑ / ↓ wrap around, past any headings
                    KeyCode::Up => {
                        let ok = |p: usize| visible.get(p).is_some_and(|&i| !items[i].header);
                        let to = (0..*selected).rev().find(|&p| ok(p)).or_else(|| (0..n).rev().find(|&p| ok(p)));
                        *selected = to.unwrap_or(*selected);
                    }
                    KeyCode::Down => {
                        let ok = |p: usize| visible.get(p).is_some_and(|&i| !items[i].header);
                        let to = (*selected + 1..n).find(|&p| ok(p)).or_else(|| (0..n).find(|&p| ok(p)));
                        *selected = to.unwrap_or(*selected);
                    }
                    KeyCode::PageUp => mv(selected, selected.saturating_sub(10), false),
                    KeyCode::PageDown => mv(selected, (*selected + 10).min(n.saturating_sub(1)), true),
                    KeyCode::Home => mv(selected, 0, true),
                    KeyCode::End => mv(selected, n.saturating_sub(1), false),
                    KeyCode::Tab | KeyCode::Right if n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + 1)
                    }
                    KeyCode::BackTab | KeyCode::Left if n_tabs > 1 => {
                        switch_tab(items, selected, filter, tabs, tab, *tab + n_tabs - 1)
                    }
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
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(None);
                        }
                        close = true;
                    }
                    // typing filters right away (the search border shows it); with vim keys a
                    // leading j/k/h/l/g/G/digit moves instead (`/` searches for those)
                    KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
                        filter.push(c);
                        *searching = true;
                        *selected = 0;
                    }
                    _ => {}
                }
                // after a filter / tab change the first row may be a heading
                if !close {
                    let vis = filter_items(items, filter);
                    *selected = skip_headers(items, &vis, (*selected).min(vis.len().saturating_sub(1)), true);
                }
            }
            Modal::Help { items, filter, selected, .. } => {
                let visible = filter_items(items, filter);
                match key.code {
                    KeyCode::Escape => help_choice = Some(None),
                    // Ctrl+C closes the topmost overlay like Esc (SPEC §6.8.1 row 6)
                    KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => help_choice = Some(None),
                    KeyCode::Enter => help_choice = Some(visible.get(*selected).copied()),
                    KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
                    KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
                        filter.push(c);
                        *selected = 0;
                    }
                    _ => {}
                }
            }
            Modal::Input { editor, reply, .. } => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
                    if let Some(r) = reply.take() {
                        let _ = r.send(None);
                    }
                    close = true;
                }
                KeyCode::Escape => {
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
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(info_max),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => *scroll = (*scroll + 10).min(info_max),
                // Ctrl+D does nothing over an overlay (SPEC §6.8.1 row 6)
                KeyCode::Char('d') if key.modifiers.contains(Modifiers::CONTROL) => {}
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
        let k = |c: KeyCode| KeyEvent::new(c, Modifiers::NONE);
        let mut rows: Vec<(&str, &str, KeyEvent)> = vec![
            ("↑", "previous item", k(KeyCode::Up)),
            ("↓", "next item", k(KeyCode::Down)),
            ("PgUp", "page up", k(KeyCode::PageUp)),
            ("PgDn", "page down", k(KeyCode::PageDown)),
            ("Home", "first item", k(KeyCode::Home)),
            ("End", "last item", k(KeyCode::End)),
            ("Enter", "choose the selected item", k(KeyCode::Enter)),
            ("/", "search (fuzzy)", k(KeyCode::Char('/'))),
            ("Esc", "clear search / close", k(KeyCode::Escape)),
        ];
        if tabs {
            rows.push(("Tab ] →", "next tab", k(KeyCode::Tab)));
            rows.push(("S-Tab [ ←", "previous tab", k(KeyCode::BackTab)));
        }
        if matches!(&self.modal, Some(Modal::Select { vim: true, .. })) {
            rows.push(("j / k", "next / previous (a number first moves that many)", k(KeyCode::Down)));
            rows.push(("g / G", "first / last", k(KeyCode::Home)));
            if tabs {
                rows.push(("h / l", "previous / next tab", k(KeyCode::Tab)));
            }
        }
        let items = rows
            .iter()
            .map(|(key, desc, _)| SelectItem {
                label: (*key).to_string(),
                detail: Some((*desc).to_string()),
                ..Default::default()
            })
            .collect();
        let acts = rows.into_iter().map(|(_, _, e)| HelpAct::Key(e)).collect();
        if let Some(m) = self.modal.take() {
            self.modal_stack.push(m);
        }
        self.modal = Some(Modal::Help { items, acts, filter: String::new(), selected: 0 });
    }

    /// `?` on an empty input (Claude Code): every key binding, searchable; Enter runs it.
    /// Bindings that a terminal / multiplexer is known to take first (SPEC §5.1).
    fn key_conflicts(&self) -> Vec<mare_tui::keyconflict::Conflict> {
        let binds: Vec<(String, String)> = self.keymap.iter().map(|(k, a)| (k.clone(), a.clone())).collect();
        let terms = mare_tui::keyconflict::terminal_id(&|k| std::env::var(k).ok());
        mare_tui::keyconflict::find(&binds, &self.conflict_table, &terms)
    }

    /// Bindings that can never be typed (a key that also starts a sequence).
    fn ambiguous_keys(&self) -> Vec<String> {
        let binds: Vec<(String, String)> = self.keymap.iter().map(|(k, a)| (k.clone(), a.clone())).collect();
        mare_tui::keyconflict::ambiguous(&binds)
    }

    /// Startup: tell the user once per distinct set of conflicts (jcode's debounce by signature).
    fn warn_key_conflicts(&mut self) {
        let c = self.key_conflicts();
        let path = mare_shared::paths::state_dir().join("key-conflicts");
        let sig = mare_tui::keyconflict::signature(&c);
        if c.is_empty() || std::fs::read_to_string(&path).ok().as_deref() == Some(sig.as_str()) {
            return;
        }
        let _ = std::fs::write(&path, &sig);
        let list: Vec<String> = c.iter().map(|c| format!("{} ({})", c.key, c.by)).collect();
        self.push_notice((
            format!("Some key bindings may never reach mare: {} — `?` shows how to fix them", list.join(", ")),
            "warning".into(),
            Instant::now(),
        ));
    }

    fn open_keymap_help(&mut self) {
        let mut binds: Vec<(String, String)> = self.keymap.iter().map(|(k, a)| (k.clone(), a.clone())).collect();
        binds.sort();
        let conflicts = self.key_conflicts();
        let items = binds
            .iter()
            .map(|(key, action)| {
                let mut detail = if action.starts_with("fn:") { "(lua function)".to_string() } else { action.clone() };
                if let Some(c) = conflicts.iter().find(|c| &c.key == key) {
                    let _ = std::fmt::Write::write_fmt(&mut detail, format_args!("  ⚠ taken by {} — {}", c.by, c.fix));
                }
                SelectItem { label: key.clone(), detail: Some(detail), ..Default::default() }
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
            None if self.select.is_some() => vec![("drag", "select text"), ("release", "copy"), ("Esc", "cancel")],
            None => vec![],
        }
    }

    fn handle_paste(&mut self, text: &str) {
        self.paste_guard.pasted(Instant::now());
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
                // terminals paste dropped files as (quoted / backslash-escaped / file://) paths,
                // several at once separated by spaces: when every one is an image file, each
                // becomes an `[Image #N]` attachment (SPEC §6.8); anything else is pasted text
                let paths = mare_tui::paste::dropped_paths(text);
                let images = !paths.is_empty()
                    && paths.iter().all(|p| {
                        let p = std::path::Path::new(p);
                        mare_binding::image::is_image_path(p) && p.is_file()
                    });
                if images {
                    let mut loaded = vec![];
                    for p in &paths {
                        match mare_binding::image::load_path(std::path::Path::new(p), 2000) {
                            Ok(img) => loaded.push(img),
                            Err(e) => {
                                self.push_notice((format!("image: {e}"), "warning".into(), Instant::now()));
                                return self.editor.handle_paste(text);
                            }
                        }
                    }
                    for (i, img) in loaded.into_iter().enumerate() {
                        if i > 0 {
                            self.editor.insert_str(" ");
                        }
                        self.attach(img);
                    }
                    return;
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
        let frame = self.anim_frame();
        let help = "↑/↓ PgUp/PgDn g/G, / search, y copy, Esc to close";
        if let Some((title, node)) = &self.transcript_src {
            let mut lines = vec![Line::styled(format!(" {title} — {help}"), theme.fg("dim")), Line::empty()];
            lines.extend(render_node(node, w, &theme, frame).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            return lines;
        }
        // committed blocks never change: render them once per open overlay (and width)
        let committed = self.committed.min(self.blocks.len());
        let stale = self.tcache.as_ref().is_none_or(|c| c.width != w || c.blocks > committed);
        if stale {
            self.tcache = Some(TranscriptCache {
                width: w,
                blocks: 0,
                prefix: vec![
                    match &self.transcript_hint {
                        Some(h) => Line::styled(format!(" Transcript · {h} — {help}"), theme.fg("dim")),
                        None => Line::styled(format!(" Transcript (expanded) — {help}"), theme.fg("dim")),
                    },
                    Line::empty(),
                ],
            });
        }
        let c = self.tcache.as_mut().expect("just set");
        for b in &mut self.blocks[c.blocks..committed] {
            c.prefix.extend(b.render(w, &theme, frame, true).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            c.prefix.push(Line::empty());
        }
        c.blocks = committed;
        let mut lines = c.prefix.clone();
        for b in &mut self.blocks[committed..] {
            lines.extend(b.render(w, &theme, frame, true).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            lines.push(Line::empty());
        }
        lines
    }

    /// Ctrl+T: expanded transcript on the alternate screen. Non-blocking — the event loop keeps
    /// running (streaming, agent, plugins); content refreshes as blocks change.
    fn transcript_overlay(&mut self) {
        self.tframe.clear();
        mare_tui::modes::set_alt_screen(true);
        let n = self.transcript_lines().len();
        self.transcript = Some(n.saturating_sub(self.height.saturating_sub(1)));
    }

    /// Ctrl+O on output already in the scrollback: the transcript, scrolled to block `i`, with a
    /// header that says why it opened (it doesn't claim the scrollback was expanded).
    fn transcript_at(&mut self, i: usize) {
        self.transcript_hint = Some("already in the scrollback, which can't be redrawn — full output here".into());
        self.tcache = None;
        self.tframe.clear();
        mare_tui::modes::set_alt_screen(true);
        let n = self.transcript_lines().len();
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        // the overlay's two header lines, then each block followed by a blank line
        let mut line = 2;
        for b in self.blocks.iter_mut().take(i) {
            line += b.render(w, &theme, frame, true).len() + 1;
        }
        let max_top = n.saturating_sub(self.height.saturating_sub(1));
        self.transcript = Some(line.min(max_top));
    }

    fn close_transcript(&mut self) {
        self.transcript_hint = None;
        self.tframe.clear();
        self.transcript = None;
        self.tcache = None;
        self.tsearch = None;
        self.transcript_src = None;
        *self.ui.transcript_title.write().unwrap() = None;
        mare_tui::modes::set_alt_screen(false);
        self.renderer.invalidate();
    }

    /// Ctrl+T `y`: the message at the reading position (a third down the page, like search) as
    /// `copy/request {text, kind, from = "transcript"}` for the `copy` plugin (SPEC §6.5.2, after
    /// pi tree-selector.ts:1226) — the Markdown source when the block has one, else its text.
    fn copy_transcript_message(&mut self) {
        if self.transcript_src.is_some() {
            return;
        }
        let page = self.height.saturating_sub(1).max(1);
        let at = self.transcript.unwrap_or(0) + page / 3;
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        // the overlay's two header lines, then each block followed by a blank line
        let mut line = 2;
        let mut found = self.blocks.len().checked_sub(1);
        for (i, b) in self.blocks.iter_mut().enumerate() {
            let n = b.render(w, &theme, frame, true).len() + 1;
            if at < line + n {
                found = Some(i);
                break;
            }
            line += n;
        }
        let Some(b) = found.and_then(|i| self.blocks.get_mut(i)) else { return };
        let text = match &b.md {
            Some(md) => md.text().to_string(),
            None => b.render(w, &theme, frame, true).iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n"),
        };
        if text.trim().is_empty() {
            return;
        }
        let kind = b.kind.clone();
        self.emit("copy/request", serde_json::json!({ "text": text, "kind": kind, "from": "transcript" }));
    }

    fn handle_transcript_key(&mut self, k: KeyEvent) {
        let page = self.height.saturating_sub(1).max(1);
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(Modifiers::CONTROL);
        // typing a search query: `/` opened it, Enter jumps to the first match, Esc cancels
        if self.tsearch.as_ref().is_some_and(|se| se.typing) {
            match k.code {
                KeyCode::Escape => self.tsearch = None,
                _ if ctrl_c => self.tsearch = None,
                KeyCode::Backspace => {
                    if let Some(se) = self.tsearch.as_mut() {
                        se.query.pop();
                    }
                }
                KeyCode::Enter => {
                    let lines = self.transcript_lines();
                    let max_top = lines.len().saturating_sub(page);
                    let se = self.tsearch.as_mut().expect("checked");
                    se.typing = false;
                    se.matches = mare_tui::search::find(&lines, &se.query);
                    let from = self.transcript.unwrap_or(0);
                    if let Some(m) = mare_tui::search::step(&se.matches, from, false) {
                        self.transcript = Some(m.saturating_sub(page / 3).min(max_top));
                    }
                }
                KeyCode::Char(c) if !k.modifiers.contains(Modifiers::CONTROL) => {
                    if let Some(se) = self.tsearch.as_mut() {
                        se.query.push(c);
                    }
                }
                _ => {}
            }
            return;
        }
        let max_top = self.transcript_lines().len().saturating_sub(page);
        match k.code {
            KeyCode::Char('/') => {
                self.tsearch = Some(TranscriptSearch { typing: true, ..Default::default() });
                return;
            }
            KeyCode::Char('y') if !k.modifiers.contains(Modifiers::CONTROL) => {
                self.copy_transcript_message();
                return;
            }
            KeyCode::Char(c @ ('n' | 'N')) if self.tsearch.is_some() => {
                let back = c == 'N';
                let se = self.tsearch.as_ref().expect("checked");
                // the match at the reading position (a third down the page) is the current one
                let cur = self.transcript.unwrap_or(0) + page / 3;
                let from = if back { cur } else { cur + 1 };
                if let Some(m) = mare_tui::search::step(&se.matches, from, back) {
                    self.transcript = Some(m.saturating_sub(page / 3).min(max_top));
                }
                return;
            }
            // Esc first clears an active search, then closes the overlay
            _ if (k.code == KeyCode::Escape || ctrl_c) && self.tsearch.is_some() => {
                self.tsearch = None;
                return;
            }
            _ => {}
        }
        let Some(top) = self.transcript.as_mut() else { return };
        match k.code {
            // Ctrl+C closes it like Esc (SPEC §6.8.1 row 6)
            _ if ctrl_c => self.close_transcript(),
            KeyCode::Escape | KeyCode::Char('q') => self.close_transcript(),
            KeyCode::Char('t') if k.modifiers.contains(Modifiers::CONTROL) => self.close_transcript(),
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
        let theme = self.theme();
        // a search reserves the last row for its prompt / match count
        let (rows, status) = match &self.tsearch {
            Some(se) => {
                let text = if se.typing {
                    format!("/{}", se.query)
                } else if se.matches.is_empty() {
                    format!("/{}  no matches", se.query)
                } else {
                    let cur = top + page / 3;
                    let i = se.matches.iter().position(|&m| m >= cur.min(top + page)).unwrap_or(0);
                    format!("/{}  {} of {}  n/N next/previous, Esc clears", se.query, i + 1, se.matches.len())
                };
                (page.saturating_sub(1).max(1), Some(Line::styled(text, theme.style("MareAccent"))))
            }
            None => (page, None),
        };
        let query = self.tsearch.as_ref().filter(|se| !se.typing).map(|se| se.query.as_str()).unwrap_or("");
        let hl = theme.style("MareAccent").reverse();
        // the screen as rows of bytes, diffed against the last frame: scrolling or a streaming
        // block rewrites only the rows that changed, an unchanged frame writes nothing
        let mut frame: Vec<String> = vec![String::new(); page + 1];
        for (i, l) in lines.iter().skip(top).take(rows).enumerate() {
            let shown = if query.is_empty() { l.clone() } else { mare_tui::search::highlight(l, query, hl) };
            frame[i] = line_to_ansi(&shown, self.width, color);
        }
        if let Some(st) = status {
            frame[page] = line_to_ansi(&st, self.width, color);
        }
        let full = self.tframe.len() != frame.len() || self.tframe_width != self.width;
        let mut s = String::new();
        for (i, row) in frame.iter().enumerate() {
            if !full && self.tframe.get(i) == Some(row) {
                continue;
            }
            // erase after an SGR reset, so no leftover background paints the cleared cells
            let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{};1H\x1b[0m\x1b[2K", i + 1));
            s.push_str(row);
        }
        if full {
            s.insert_str(0, "\x1b[H\x1b[0m\x1b[2J");
        }
        self.tframe = frame;
        self.tframe_width = self.width;
        if s.is_empty() {
            return;
        }
        s.insert_str(0, "\x1b[?2026h");
        s.push_str("\x1b[?2026l");
        mare_tui::out::write(s.into_bytes());
    }

    // --------------------------------------------------------------
    // frame
    // --------------------------------------------------------------
    /// One line about what the current frame contains (slow-frame ring, `/profile`).
    fn frame_summary(&self) -> String {
        format!(
            "blocks {} (live {}), widgets {}, held commits {}, {}x{}{}",
            self.blocks.len(),
            self.blocks.len() - self.committed,
            self.widgets.len(),
            self.held.len(),
            self.width,
            self.height,
            if self.transcript.is_some() { ", transcript open" } else { "" }
        )
    }

    /// Commits pass `ui/commit:before` listeners (if any) before they reach scrollback.
    fn route_commit(&mut self, commit: Vec<Line>) -> Vec<Line> {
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
    fn commit_ready(&mut self, id: u64, lines: Option<Vec<String>>) {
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
    fn drain_held(&mut self) -> Vec<Line> {
        self.held.drain(..).flat_map(|h| h.ready.unwrap_or(h.lines)).collect()
    }

    /// Terminal capabilities: static table + probe answers + the user's `terminal_caps` entries,
    /// stored for `mare.ui.caps()` and passed through the `ui/caps` waterfall (SPEC §6.4.1).
    fn publish_caps(&mut self, probe: &mare_tui::term_input::Probe) {
        let env = |k: &str| std::env::var(k).ok();
        let mux = if env("ZELLIJ").is_some() {
            "zellij"
        } else if env("TMUX").is_some() {
            "tmux"
        } else if env("STY").is_some() {
            "screen"
        } else {
            ""
        };
        let mut caps = serde_json::json!({
            "sync": self.renderer.caps.sync,
            "scroll_region": self.renderer.caps.scroll_region,
            "position_known": self.renderer.scroll_insert_ready(),
            "truecolor": self.renderer.color == ColorMode::TrueColor,
            "no_color": self.renderer.color == ColorMode::NoColor,
            "grapheme": probe.grapheme.unwrap_or(false),
            "kitty_keyboard": probe.kitty.is_some(),
            "probed": probe.cursor_row.is_some() || probe.sync.is_some(),
            "term": env("TERM").unwrap_or_default(),
            "term_program": env("TERM_PROGRAM").unwrap_or_default(),
            "multiplexer": mux,
            // the static capability table (SPEC §5.1; jcode): Terminal.app before macOS Tahoe
            // draws many emoji one cell wide (the ui plugin picks ASCII icons there)
            "emoji_wide": mare_tui::termcaps::detect(&env).is_none_or(|c| c.emoji_wide),
            "terminal": mare_tui::termcaps::detect(&env).map(|c| c.name).unwrap_or(""),
            // the width rule (SPEC §6.4.1): MARE_WIDTH_METHOD, then the mode 2027 answer, then
            // the table — "unicode" (grapheme clusters) or "wcwidth" (code point by code point)
            "width_method": mare_tui::termcaps::width_method(&env, probe.grapheme_set).name(),
            // SPEC §6.5.1 / §6.5.3: image protocol, OSC 8 links, cell size, what the probe heard
            "images": image_protocol(&self.host.kernel.config(), &env, Some(probe)).name(),
            "hyperlinks": hyperlinks_by_env(&env),
            "xtversion": probe.xtversion.clone().unwrap_or_default(),
            "da1": probe.da1.clone(),
            "cell_px": probe.cell_px.map(|(w, h)| serde_json::json!([w, h])).unwrap_or(serde_json::Value::Null),
        });
        // `terminal_caps = { { match = { TERM_PROGRAM = "…" }, caps = { sync = false } }, … }`
        if let Some(entries) = self.host.kernel.config().get("terminal_caps").and_then(|v| v.as_array().cloned()) {
            for e in entries {
                let matches = e.get("match").and_then(|m| m.as_object()).is_none_or(|m| {
                    m.iter().all(|(k, v)| env(k).is_some_and(|have| v.as_str().is_some_and(|want| have.contains(want))))
                });
                if let (true, Some(over)) = (matches, e.get("caps").and_then(|c| c.as_object())) {
                    for (k, v) in over {
                        caps[k] = v.clone();
                    }
                }
            }
        }
        self.apply_caps(caps.clone());
        if self.host.kernel.listener_count("ui/caps") > 0 {
            let (h, tx) = (self.host.clone(), self.app_tx.clone());
            tokio::task::spawn_local(async move {
                let lua = h.lua();
                let Ok(v) = mare_shared::lua::json_to_lua(lua, &caps) else { return };
                let out = h.kernel.waterfall("ui/caps", v, mlua::MultiValue::new()).await;
                if let Ok(j) = mare_shared::lua::lua_to_json(lua, out)
                    && j.is_object()
                {
                    let _ = tx.send(AppMsg::Caps(j));
                }
            });
        }
    }

    fn apply_caps(&mut self, caps: serde_json::Value) {
        if let Some(b) = caps.get("sync").and_then(|v| v.as_bool()) {
            self.renderer.caps.sync = b;
        }
        if let Some(b) = caps.get("scroll_region").and_then(|v| v.as_bool()) {
            self.renderer.caps.scroll_region = b;
        }
        // NO_COLOR stays in force whatever the terminal can do
        if let Some(b) = caps.get("truecolor").and_then(|v| v.as_bool())
            && self.renderer.color != ColorMode::NoColor
        {
            self.renderer.color = if b { ColorMode::TrueColor } else { ColorMode::Ansi256 };
        }
        if let Some(m) =
            caps.get("width_method").and_then(|v| v.as_str()).and_then(mare_shared::style::WidthMethod::parse)
        {
            mare_shared::style::set_width_method(m);
        }
        if let Some(p) = caps.get("images").and_then(|v| v.as_str()).and_then(mare_tui::image::Protocol::parse) {
            mare_tui::image::set_protocol(p);
        }
        if let Some([w, h]) = caps
            .get("cell_px")
            .and_then(|v| v.as_array())
            .map(|a| [a.first().and_then(|v| v.as_u64()).unwrap_or(0), a.get(1).and_then(|v| v.as_u64()).unwrap_or(0)])
        {
            mare_tui::image::set_cell_px(w as u32, h as u32);
        }
        if let Some(b) = caps.get("hyperlinks").and_then(|v| v.as_bool()) {
            self.ui.theme.write().unwrap().md.osc8 = b;
            mare_shared::style::theme_changed();
        }
        *self.ui.caps.write().unwrap() = caps;
    }

    /// Resize reflow (SPEC §6.4.1, Codex): re-render committed history at the current width from
    /// the in-memory records, clear the terminal's scrollback and screen, and replay all of it
    /// (up to the terminal's row cap). A streaming block's committed part is recomputed from its
    /// committed *source position*, not the old row count.
    fn rebuild_history(&mut self) {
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
            let mut r = self.blocks[idx].render(w, &theme, 0, self.expand_all);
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

    fn render(&mut self) {
        if self.transcript.is_some() {
            return self.render_transcript();
        }
        let theme = self.theme();
        let w = self.width.max(10);
        let frame = self.anim_frame();

        // 0. captured external output: at most 8 lines a frame, above everything else
        let mut commit: Vec<Line> = vec![];
        let ext = mare_tui::capture::take_frame();
        if !ext.is_empty() {
            let base = theme.fg("dim");
            commit.extend(ext.iter().map(|t| mare_shared::ansi::sgr_line(t, base)));
            let plain: Vec<String> = ext.iter().map(|t| mare_shared::ansi::sanitize(t, false)).collect();
            self.emit("ui/external_output", serde_json::json!({ "lines": plain }));
        }

        // 1. commit finished leading blocks into scrollback
        while self.committed < self.blocks.len() && self.blocks[self.committed].finished {
            let idx = self.committed;
            let partial = self.blocks[idx].partial;
            // a picture still being prepared: the block stays live (rows reserved) until it's
            // ready, or until the wait limit turns it into text (SPEC §6.5.1)
            let (block, expand_all) = (&mut self.blocks[idx], self.expand_all);
            let (lines, settled) =
                self.image_hold.draw(block.id, Instant::now(), || block.render(w, &theme, frame, expand_all));
            if !settled {
                break;
            }
            if partial == 0 && (idx > 0 || !commit.is_empty()) {
                commit.push(Line::empty());
            }
            commit.extend(lines.into_iter().skip(partial));
            // drop streaming caches of committed blocks to save memory
            // scrollback holds the final text; keep only the source (Ctrl+T re-renders on demand)
            if let Some(md) = self.blocks[idx].md.as_mut() {
                md.drop_cache();
            }
            self.committed += 1;
        }

        // 1b. a streaming answer: its finished top-level blocks move into scrollback while it
        //     streams (the last block stays live — the next line may still change it); rows are
        //     paced by Codex's adaptive chunking: one per frame, or the whole backlog under a
        //     burst (SPEC §6.4.1 流式 Markdown)
        // the streaming block's rows from its committed part on, built once per frame and
        // reused for the live area below
        let mut stream_rows: Option<(usize, usize, Vec<Line>)> = None;
        if self.committed < self.blocks.len() {
            let idx = self.committed;
            let now = Instant::now();
            let b = &mut self.blocks[idx];
            if !b.finished && b.node.is_none() && b.expanded.is_none() && b.kind == "assistant" && b.md.is_some() {
                let skip = b.partial;
                let waited = mare_tui::image::waited();
                let lines = b.render_from(w, &theme, frame, skip);
                let (stable, src) = b.md.as_ref().map(|m| (m.stable_lines(), m.stable_src())).unwrap_or((0, 0));
                b.sc.sync_from(&lines, skip, stable, src, now);
                // nothing moves to the scrollback while a picture in it is being prepared
                let rows = if mare_tui::image::waited() == waited { b.sc.tick(now) } else { vec![] };
                if !rows.is_empty() {
                    if b.partial == 0 && (idx > 0 || !commit.is_empty()) {
                        commit.push(Line::empty());
                    }
                    commit.extend(rows);
                    b.partial = b.sc.drained;
                }
                stream_rows = Some((idx, skip, lines));
            }
        }

        // 1c. `ui/commit:before` may rewrite or append to the lines (held until it answers;
        //     they stay visible in the live area meanwhile, and commits keep their order)
        let commit = self.route_commit(commit);

        // 2. live area
        let mut live: Vec<Line> = vec![];
        for h in &self.held {
            live.extend(h.lines.iter().cloned());
        }
        for i in self.committed..self.blocks.len() {
            let partial = self.blocks[i].partial;
            if i > 0 && partial == 0 {
                live.push(Line::empty());
            }
            match stream_rows.take_if(|(si, _, _)| *si == i) {
                Some((_, skip, rows)) => live.extend(rows.into_iter().skip(partial.saturating_sub(skip))),
                None => live.extend(self.blocks[i].render(w, &theme, frame, self.expand_all).into_iter().skip(partial)),
            }
        }
        if !live.is_empty() || self.committed > 0 {
            live.push(Line::empty());
        }
        // working indicator: "esc to interrupt"; once interrupted and until it has stopped, how
        // to force the stop instead (SPEC §6.8.1)
        if self.stopping() {
            live.push(Line::new(vec![
                Span::styled(format!("{} ", spinner_glyph(frame)), theme.fg("MareSpinner")),
                Span::styled(STOP_HINT, theme.fg("dim")),
            ]));
        } else if let Some((label, detail, started)) = &self.working {
            let secs = started.elapsed().as_secs();
            let mut l = Line::new(vec![
                Span::styled(format!("{} ", spinner_glyph(frame)), theme.fg("MareSpinner")),
                Span::styled(format!("{label}…"), theme.fg("MareSpinner")),
            ]);
            let mut extra = vec![format!("{secs}s")];
            if let Some(d) = detail {
                extra.push(d.clone());
            }
            extra.push("esc to interrupt".into());
            if let Some(h) = self.background_hint(label) {
                extra.push(h);
            }
            l.push(Span::styled(format!(" ({})", extra.join(" · ")), theme.fg("dim")));
            live.push(l);
        }
        for ((slot, _, _), n) in &self.widgets {
            if slot == "above-editor" {
                live.extend(render_node(n, w, &theme, frame));
            }
        }
        // notifications: expire old cards (drawn later, over the right of the live area)
        self.notices.retain(|(_, _, at)| at.elapsed() < NOTICE_LIFE);
        // the interrupted work has stopped: the next Ctrl+C is a normal one again
        if self.interrupted.is_some() && !self.stopping() {
            self.interrupted = None;
        }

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
                        // item descriptions are muted (dim is for hints, placeholders, versions)
                        l.push(Span::styled(format!("  {d}"), theme.fg("muted")));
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
                        if it.header {
                            return Line::styled(it.label.clone(), theme.fg("MareDim"));
                        }
                        let mut l = Line::new(frame::highlight_matches(&it.label, filter, Style::new(), hl));
                        if let Some(d) = &it.detail {
                            l.push(Span::styled("  ", Style::new()));
                            l.spans.extend(frame::highlight_matches(d, filter, theme.style("MareMuted"), hl));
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
                // centered dialog: title, then [Y]es [N]o with the current one reversed (Yazi
                // confirm) — drawn by the Lua component `mare.ui.Confirm`, this as the fallback
                pop_w = w.saturating_sub(4).clamp(24, 60);
                let yes = items.first().map(|i| i.label.as_str()).unwrap_or("Yes");
                let no = items.get(1).map(|i| i.label.as_str()).unwrap_or("No");
                if let Some(rows) = self.confirm_rows(title, yes, no, *selected, pop_w, &theme) {
                    boxed = rows;
                } else {
                    let btn = |label: &str, on: bool| {
                        let st =
                            if on { theme.style("MareSelection").bold().reverse() } else { theme.style("MareMuted") };
                        Span::styled(format!(" {label} "), st)
                    };
                    let yes = items.first().map(|i| i.label.as_str()).unwrap_or("Yes");
                    let no = items.get(1).map(|i| i.label.as_str()).unwrap_or("No");
                    let fmt = |s: &str| match s.chars().next() {
                        Some(c) => format!("[{}]{}", c.to_uppercase(), &s[c.len_utf8()..]),
                        None => String::new(),
                    };
                    let buttons = Line::new(vec![
                        btn(&fmt(yes), *selected == 0),
                        Span::raw("   "),
                        btn(&fmt(no), *selected == 1),
                    ]);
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
            }
            Some(Modal::Select { title, items, filter, selected, tabs, tab, searching, body, .. }) => {
                let preview = filter_items(items, filter).get(*selected).and_then(|&i| items[i].preview.as_ref());
                let wide = w >= 84;
                if preview.is_some() {
                    pop_w = w.saturating_sub(2).clamp(20, 140);
                }
                let list_w = if preview.is_some() && wide { (pop_w * 2 / 5).max(24) } else { pop_w };
                let (mut rows, scroll, n) = render_list(items, filter, *selected, list_w - 4);
                let names: Vec<String> = tabs.iter().map(|t| t.name.clone()).collect();
                let fr = self.select_frame(title, &names, *tab, *searching || !filter.is_empty(), &theme);
                if *searching || !filter.is_empty() {
                    let mut l = Line::new(fr.search.clone());
                    l.push(Span::raw(filter.clone()));
                    l.spans.extend(fr.cursor.iter().cloned());
                    rows.insert(0, l);
                }
                if n == 0 {
                    rows.push(fr.empty.clone());
                }
                if !body.is_empty() {
                    let mut head = vec![];
                    for b in body {
                        head.extend(wrap_line(&Line::raw(b.clone()), list_w.saturating_sub(4).max(8)));
                    }
                    head.push(Line::empty());
                    rows.splice(0..0, head);
                }
                let mut o = frame::BoxOpts::new(set, theme.style(&fr.border));
                o.title = fr.title.clone();
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style(&fr.footer_style);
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
                        let mut po = frame::BoxOpts::new(set, theme.style(&fr.preview_border));
                        po.title = fr.preview_title.clone();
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
                let fr = self.select_frame("Keys", &[], 0, !filter.is_empty(), &theme);
                let mut l = Line::new(fr.search.clone());
                l.push(Span::raw(filter.clone()));
                l.spans.extend(fr.cursor.iter().cloned());
                rows.insert(0, l);
                if n == 0 {
                    rows.push(fr.empty.clone());
                }
                let mut o = frame::BoxOpts::new(set, theme.style(&fr.border));
                o.title = fr.title.clone();
                o.footer = (n > 0).then(|| format!("{} of {n}", (*selected + 1).min(n)));
                o.footer_style = theme.style(&fr.footer_style);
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
                self.info_scroll_max = lines.len().saturating_sub(max);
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
        // shell mode (SPEC §6.8, Claude Code bash mode): `!` on an empty input enters it; the
        // marks become the prompt (`! ` / `!! `) and the border takes the accent color
        let shell = self.editor.shell_level();
        let bash_mode = shell > 0;
        let placeholder = match shell {
            0 => placeholder,
            1 => "Shell command… (esc to leave shell mode)".into(),
            _ => "Shell command, output kept out of the context… (esc to leave)".into(),
        };
        let opts = EditorRenderOpts {
            prompt: if bash_mode { format!("{} ", "!".repeat(shell as usize)) } else { self.editor_prompt.clone() },
            placeholder,
            max_height: (self.height / 3).max(3),
            border_color: if bash_mode { Some("MareAccent".into()) } else { self.editor_border.clone() },
        };
        let r = self.editor.render(w, &theme, &opts);
        let mut editor_top = live.len();
        let mut cursor: Option<(usize, usize)> =
            if self.modal.is_none() { Some((live.len() + r.cursor.0 as usize, r.cursor.1 as usize)) } else { None };
        live.extend(r.lines);

        // the popup's first row: notification cards stay above it, never over a dialog
        let mut pop_top: Option<usize> = None;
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
            pop_top = Some(top);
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
        if let Some(l) = self.pending_approvals.line(&theme) {
            live.extend(wrap_line(&l, w));
        }
        // status bar
        live.push(self.status_line(w, &theme, frame));
        let max_h = self.height.saturating_sub(1).max(4);

        // notification cards at the right of the live area, newest at the top (Yazi notify). With
        // a popup open (an approval, a select, a picker) a card never covers it and never grows
        // the live area (that would push the conversation into the scrollback): only the whole
        // cards that fit in the rows already above the popup show, and the rest wait — they
        // don't expire until the popup closes and they can be seen
        if !self.notices.is_empty() {
            // the rows above the popup that stay on screen
            let budget = pop_top.map(|top| top.saturating_sub(live.len().saturating_sub(max_h)));
            let mut deferred = false;
            let cw = (w / 2).clamp(24, 44).min(w);
            // (x, row): a widened first-run card starts further left
            let mut cards: Vec<(usize, Line)> = vec![];
            for (text, level, _) in self.notices.iter().rev() {
                let (style, name, icon) = match level.as_str() {
                    "error" => ("MareNotifyError", "Error", icon_for(&theme, "error")),
                    "warning" | "warn" => ("MareNotifyWarn", "Warning", icon_for(&theme, "warn")),
                    _ => ("MareNotifyInfo", if level == "success" { "Done" } else { "Info" }, icon_for(&theme, "info")),
                };
                let body_at = |cw: usize| {
                    let mut body = vec![];
                    for part in text.lines().take(4) {
                        body.extend(wrap_line(&Line::raw(expand_tabs(part)), cw - 4));
                    }
                    body
                };
                let mut card_w = cw;
                let mut body = body_at(cw);
                let mut max_rows = 5;
                if self.first_card.as_deref() == Some(text.as_str()) && text.contains('\n') {
                    // the first-run card with extra lines (the Windows network caveat and terminal
                    // hint) is never taller than its first line alone: it widens instead, so a
                    // first launch doesn't push the conversation into the scrollback
                    let first = text.lines().next().unwrap_or_default();
                    max_rows = wrap_line(&Line::raw(expand_tabs(first)), cw - 4).len().clamp(1, 5);
                    while body.len() > max_rows && card_w < w {
                        card_w = (card_w + 4).min(w);
                        body = body_at(card_w);
                    }
                }
                body.truncate(max_rows);
                let mut o = frame::BoxOpts::new(set, theme.style(style));
                o.title = vec![Span::styled(format!("{icon} {name}"), theme.style(style))];
                let x = w.saturating_sub(card_w);
                let card = frame::boxed(&body, card_w, &o);
                if budget.is_some_and(|b| cards.len() + card.len() > b) {
                    deferred = true;
                    break;
                }
                cards.extend(card.into_iter().map(|l| (x, l)));
            }
            let room = pop_top.unwrap_or(editor_top);
            if room < cards.len() {
                let extra = cards.len() - room;
                for _ in 0..extra {
                    live.insert(0, Line::empty());
                }
                editor_top += extra;
                cursor = cursor.map(|(r, c)| (r + extra, c));
            }
            for (i, (x, c)) in cards.iter().enumerate() {
                live[i] = overlay_line(&live[i], *x, c);
            }
            let _ = editor_top;
            if deferred {
                let now = Instant::now();
                for n in &mut self.notices {
                    n.2 = now;
                }
            }
        }
        // cap to the terminal height (keep the bottom: editor + status)
        if live.len() > max_h {
            let cut = live.len() - max_h;
            live.drain(..cut);
            cursor = cursor.map(|(r, c)| (r.saturating_sub(cut), c));
        }
        // select mode: keep what's drawn (the text to copy) and where it sits on screen; the
        // selection shows in reverse video
        if let Some(sel) = self.select {
            self.sel_live = live.clone();
            if let Some((a, b)) = sel.range() {
                highlight_selection(&mut live, a, b, w);
            }
        }
        self.renderer.draw(&commit, &live, cursor);
        if self.select.is_some() {
            // the live area's top row: known from the startup probe; else it sits at the bottom
            // of a filled screen
            self.sel_top = self.renderer.top().unwrap_or_else(|| self.height.saturating_sub(live.len()) + 1);
        }
    }

    fn status_line(&self, w: usize, theme: &Theme, frame: usize) -> Line {
        // an overlay is open: the status bar becomes its key hints (lazygit options bar)
        let mut hints: Vec<(String, String)> =
            self.modal_hints().into_iter().map(|(k, d)| (k.to_string(), d.to_string())).collect();
        // a select's extra action keys (`mare.ui.select{keys=…}`), before "Esc cancel"
        if let Some(Modal::Select { keys, searching: false, .. }) = &self.modal {
            let at = hints.iter().position(|(k, _)| k == "Esc").unwrap_or(hints.len());
            for (i, (c, label)) in keys.iter().enumerate() {
                hints.insert(at + i, (key_name(*c), if label.is_empty() { "action".into() } else { label.clone() }));
            }
        }
        if !hints.is_empty() {
            // the Lua component `mare.ui.KeyHints` (cached per hint set); this as the fallback
            if let Some(l) = self.hints_line(&hints, theme) {
                return truncate_line(&l, w);
            }
            let mut l = Line::new(vec![Span::raw(" ")]);
            for (i, (k, d)) in hints.iter().enumerate() {
                if i > 0 {
                    l.push(Span::styled(" │ ", theme.fg("MareSubtle")));
                }
                l.push(Span::styled(k.clone(), theme.style("MareKeyHint")));
                l.push(Span::styled(format!(" {d}"), theme.fg("MareDim")));
            }
            return truncate_line(&l, w);
        }
        let sep = Span::styled(" · ", theme.fg("subtle"));
        let mut left: Vec<Span> = vec![Span::raw("  ")];
        let mut right: Vec<Span> = vec![];
        // spans of the first left segment (the permission-mode badge): kept when narrow
        let mut badge_end = 0;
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
            if align != "right" && badge_end == 0 {
                badge_end = left.len();
            }
        }
        if self.startup_error.is_some() {
            left.push(sep.clone());
            left.push(Span::styled("Startup blocked", theme.fg("dim")));
        }
        if let Some(h) = &self.hint {
            left.push(sep.clone());
            left.push(Span::styled(h.clone(), theme.fg("dim")));
        }
        let lw: usize = left.iter().map(Span::width).sum();
        let rw: usize = right.iter().map(Span::width).sum();
        if lw + rw + 2 < w {
            let mut l = Line::new(left);
            l.push(Span::raw(" ".repeat(w - lw - rw - 1)));
            for s in right {
                l.push(s);
            }
            return truncate_line(&l, w);
        }
        // too narrow (Codex `footer.rs` keeps its mode indicator): the mode badge stays whole,
        // the rest of the left side gives way first, then the right side is cut at its end
        let rest = left.split_off(badge_end.min(left.len()));
        let bw: usize = left.iter().map(Span::width).sum();
        let mut l = Line::new(left);
        let rest_room = w.saturating_sub(bw + rw + 1);
        if rest_room >= 6 {
            l.spans.extend(truncate_line(&Line::new(rest), rest_room).spans);
        }
        let used = l.width();
        let room = w.saturating_sub(used + 1);
        if room >= 4 && !right.is_empty() {
            let r = truncate_line(&Line::new(right), room);
            l.push(Span::raw(" ".repeat(w - used - r.width())));
            l.spans.extend(r.spans);
        }
        truncate_line(&l, w)
    }
}

/// Read the startup probe's replies (the query itself went out through the write exit, in
/// order with the frames). Waits for the DA1 fence with a hard deadline (`select(2)`, which works
/// on macOS ttys). Runs once, before the event reader starts.
#[cfg(unix)]
fn read_probe() -> ProbeReply {
    // the query is queued behind earlier frames: make sure it is out before the deadline starts
    mare_tui::out::wait_idle(Duration::from_millis(100));
    // one batch, 100ms (Codex terminal_probe.rs)
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut buf: Vec<u8> = Vec::with_capacity(128);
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
        let mut chunk = [0u8; 512];
        // SAFETY: reading into a stack buffer of the given length
        let n = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        // the DA1 reply (`ESC [ ? … c`) comes last: stop as soon as it arrived
        if mare_tui::term_input::probe_complete(&buf) {
            break;
        }
    }
    let rgb = parse_osc11(&String::from_utf8_lossy(&buf));
    (rgb, mare_tui::term_input::parse_probe(&buf), strip_replies(&buf))
}

#[cfg(not(unix))]
fn read_probe() -> ProbeReply {
    (None, Default::default(), vec![])
}

/// Replay bytes typed during the background query as key presses (text, Enter, Tab, Backspace).
fn replay_keys(app: &mut App, bytes: &[u8]) {
    for k in decode_keys(bytes) {
        app.handle_key(k);
    }
}

/// Probe result: background RGB (OSC 11), the capability answers, keys typed meanwhile.
type ProbeReply = (Option<[u8; 3]>, mare_tui::term_input::Probe, Vec<u8>);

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
/// How a select action key is shown: `d`, or `^D` for a Ctrl key (kept as a control character).
fn key_name(c: char) -> String {
    match c {
        '\t' => "Tab".into(),
        c if (c as u32) < 0x20 => format!("^{}", ((c as u8) | 0x40) as char),
        c => c.to_string(),
    }
}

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

/// Non-key terminal events (paste, focus, resize).
fn handle_event(app: &mut App, ui: &UiShared, ev: Event) {
    use std::sync::atomic::Ordering::Relaxed;
    match ev {
        Event::Paste(s) => app.handle_paste(&s),
        // focus is unknown until the terminal reports it (`focus_known`, mare.ui.notify_os)
        Event::FocusIn => {
            ui.focused.store(true, Relaxed);
            ui.focus_known.store(true, Relaxed);
        }
        Event::FocusOut => {
            ui.focused.store(false, Relaxed);
            ui.focus_known.store(true, Relaxed);
        }
        Event::Mouse(m) => app.handle_mouse(m),
        Event::WindowResized(size) => {
            let (nw, nh) = (size.cols, size.rows);
            let lw = app.layout_width(nw);
            app.width = lw as usize;
            app.height = nh as usize;
            ui.width.store(lw, Relaxed);
            ui.height.store(nh, Relaxed);
            app.renderer.resize(nw as usize, nh as usize);
            app.reflow.resized(lw as usize, Instant::now());
            app.emit("ui/resize", serde_json::json!({ "width": lw, "height": nh }));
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
    if let Ok((w, h)) = tty::size() {
        let lw = app.layout_width(w);
        app.width = lw as usize;
        app.height = h as usize;
        app.ui.width.store(lw, std::sync::atomic::Ordering::Relaxed);
        app.ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
        app.renderer.resize(w as usize, h as usize);
    }
    app.renderer.invalidate();
    app.emit("ui/resume", serde_json::json!({}));
}

/// Input available while a missing package is being installed. Nothing is sent or kept for later
/// until the full host (including configured plugins and permissions) has started: Enter leaves
/// the text in the input box and says so (pi `handleStartupSubmit`).
struct StartupInput {
    editor: Editor,
    renderer: Renderer,
    /// Enter was pressed: the status line says startup is still in progress
    refused: bool,
    width: u16,
    height: u16,
    margin: usize,
    /// the host's latest installation progress line (SPEC §3.3: shown in the activity area)
    progress: Option<String>,
}

impl StartupInput {
    fn new(width: u16, height: u16, margin: usize) -> Self {
        let mut renderer = Renderer::new((width as usize).saturating_sub(margin).max(1));
        renderer.height = height as usize;
        Self { editor: Editor::new(), renderer, refused: false, width, height, margin, progress: None }
    }

    fn render(&mut self, ui: &UiShared) {
        let theme = ui.theme.read().unwrap().clone();
        let opts = EditorRenderOpts { placeholder: "Type while plugins install".into(), ..Default::default() };
        let edit = self.editor.render(self.renderer.width, &theme, &opts);
        let what = self.progress.as_deref().unwrap_or("Installing required plugins…");
        let status = if self.refused {
            format!("{what} — startup is still in progress; press Enter once it's ready")
        } else {
            what.to_string()
        };
        let mut lines = vec![Line::raw(status)];
        lines.extend(edit.lines);
        let cursor = Some((edit.cursor.0 as usize + 1, edit.cursor.1 as usize));
        self.renderer.draw(&[], &lines, cursor);
    }

    /// Returns false when the user cancels startup.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Key(key) => {
                if key.kind == KeyEventKind::Press && key.modifiers.contains(Modifiers::CONTROL) {
                    if key.code == KeyCode::Char('c') {
                        if self.editor.text().is_empty() {
                            return false;
                        }
                        self.editor.clear_undoable();
                        return true;
                    }
                    if key.code == KeyCode::Char('d') && self.editor.text().is_empty() {
                        return false;
                    }
                }
                if let EditorAction::Submit(text) = self.editor.handle_key(key) {
                    self.editor.set_text(&text);
                    self.refused |= !text.trim().is_empty();
                }
            }
            Event::Paste(text) => self.editor.handle_paste(&text),
            Event::WindowResized(size) => {
                self.width = size.cols.max(1);
                self.height = size.rows.max(1);
                self.renderer.width = (self.width as usize).saturating_sub(self.margin).max(1);
                self.renderer.height = self.height as usize;
            }
            _ => {}
        }
        true
    }
}

/// Terminal modes for the TUI (`mare_tui::modes`: kitty keyboard owned and popped exactly
/// once, handoff to editors and the shell, the exit reset list). Every byte goes through the
/// single write exit.
struct TermGuard;

impl TermGuard {
    fn enter() -> Result<Self> {
        tty::enter_raw()?;
        mare_tui::modes::enter();
        // no terminal teardown in a panic hook: panics unwind, and one caught inside a Lua
        // callback (a plugin error) must leave the TUI running; a fatal one unwinds through
        // `drop` below, which restores the terminal
        crate::TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(Self)
    }

    /// The probe found the kitty keyboard protocol: push the flags (once).
    fn enable_kitty(&self) {
        mare_tui::modes::enable_kitty();
    }

    /// Hand the terminal back in its original state (exit, Ctrl+Z, external editor).
    fn leave(&self) {
        hand_off_terminal();
    }

    /// Back from a handoff: the same modes `enter` set up.
    fn reenter(&self) {
        take_back_terminal();
    }
}

/// Give the terminal to another program (or back to the shell): our modes off, raw mode off.
pub(crate) fn hand_off_terminal() {
    mare_tui::modes::leave();
    tty::leave_raw();
    crate::TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn take_back_terminal() {
    let _ = tty::enter_raw();
    crate::TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    mare_tui::modes::resume();
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        self.leave();
        // the console modes and code pages as they were (Windows), the SIGWINCH handler off
        tty::close();
        // a panic is unwinding out of the TUI: the hook stayed silent, report it now
        if std::thread::panicking()
            && let Some(p) = crate::write_crash_report()
        {
            eprintln!("mare crashed; report saved to {}", p.display());
            // Alacritty / WezTerm don't reset a leftover kitty keyboard mode on their own
            eprintln!("if the terminal behaves oddly (keys, cursor), run `reset`");
        }
    }
}

/// OSC 8 hyperlinks by environment (pi `detectCapabilitiesFromEnvironment`): only terminals known
/// to render them; unknown ones get `text (url)` so the URL never disappears (SPEC §6.5.3).
fn hyperlinks_by_env(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let lower = |k: &str| var(k).unwrap_or_default().to_ascii_lowercase();
    let (prog, term) = (lower("TERM_PROGRAM"), lower("TERM"));
    if var("TMUX").is_some() || term.starts_with("tmux") || term.starts_with("screen") {
        return false;
    }
    if lower("TERMINAL_EMULATOR") == "jetbrains-jediterm" {
        return false;
    }
    ["herdr", "rex", "kitty", "ghostty", "wezterm", "warpterminal", "iterm.app", "alacritty", "vscode", "zed"]
        .contains(&prog.as_str())
        || var("KITTY_WINDOW_ID").is_some()
        || var("WEZTERM_PANE").is_some()
        || var("GHOSTTY_RESOURCES_DIR").is_some()
        || var("ITERM_SESSION_ID").is_some()
        || var("WT_SESSION").is_some()
        || var("ALACRITTY_WINDOW_ID").is_some()
        || term.contains("kitty")
        || term.contains("ghostty")
        || term.starts_with("alacritty")
}

/// Image protocol (SPEC §6.5.1): `images_protocol` wins, else environment then probe.
fn image_protocol(
    config: &serde_json::Value,
    var: &dyn Fn(&str) -> Option<String>,
    probe: Option<&mare_tui::term_input::Probe>,
) -> mare_tui::image::Protocol {
    use mare_tui::image::{Protocol, detect};
    if let Some(p) = config.get("images_protocol").and_then(|v| v.as_str()).and_then(Protocol::parse) {
        return p;
    }
    match probe {
        Some(p) => detect(var, p.xtversion.as_deref(), &p.da1),
        None => mare_tui::image::detect_env(var).unwrap_or(Protocol::None),
    }
}

impl App {
    /// The app state for a `w`×`h` terminal (no terminal is touched: `run` and the e2e
    /// [`testkit`] both start here).
    fn new(host: Arc<Host>, ui: Arc<UiShared>, app_tx: mpsc::UnboundedSender<AppMsg>, w: u16, h: u16) -> Self {
        let keymap = ui.keymap.read().unwrap().clone();
        let startup_hint = crate::terminal::first_launch_hint(&mare_shared::paths::state_dir());
        let mut app = Self {
            host,
            ui,
            blocks: vec![],
            committed: 0,
            widgets: BTreeMap::new(),
            status: BTreeMap::new(),
            working: None,
            // Windows: one-time hint about the console host / Windows Terminal keys (SPEC §2.2)
            notices: startup_hint.iter().map(|h| (h.clone(), "warning".to_string(), Instant::now())).collect(),
            startup_card: startup_hint.clone(),
            first_card: startup_hint,
            started_at: Instant::now(),
            editor: Editor::new(),
            starting: true,
            startup_prompt: None,
            startup_error: None,
            startup_watch: vec![],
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
            interrupted: None,
            in_tmux: std::env::var_os("TMUX").is_some(),
            quit: false,
            exit_guard: false,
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
            reflow: Default::default(),
            burst: Default::default(),
            burst_enabled: cfg!(windows),
            conflict_table: mare_tui::keyconflict::builtin(),
            paste_guard: Default::default(),
            tcache: None,
            tsearch: None,
            reflow_cap: mare_tui::reflow::max_rows(&|k| std::env::var(k).ok()),
            info_scroll_max: usize::MAX,
            transcript_hint: None,
            tframe: Vec::new(),
            tframe_width: 0,
            held: Default::default(),
            held_seq: 0,
            image_hold: Default::default(),
            margin: 0,
            theme_cache: Default::default(),
            reduce_motion: false,
            hints_cache: Default::default(),
            frame_cache: Default::default(),
            confirm_cache: Default::default(),
            select: None,
            sel_live: vec![],
            sel_top: 1,
            pending_approvals: Default::default(),
        };
        app.renderer.height = h as usize;
        app.editor.enable_shell_mode();
        let tx = app.app_tx.clone();
        if let Err(e) = crate::approvals::listen(&app.host, move |l| {
            let _ = tx.send(AppMsg::PendingApprovals(l));
        }) {
            tracing::warn!("approval queue listener: {e}");
        }
        app
    }

    /// The width layout uses for a terminal `w` cells wide (the tmux / screen margin taken off).
    fn layout_width(&self, w: u16) -> u16 {
        w.saturating_sub(self.margin as u16).max(1)
    }
}

/// The trust overlay (SPEC §3.3 part four, after Codex `tui/src/onboarding/trust_directory.rs`):
/// a normal select (so the same keys, hint bar and test harness apply) shown over the live first
/// frame; the answer goes to [`Host::answer_trust`], which loads the project's resources on
/// "Trust and load". Esc means "Not now".
/// The notice while startup is blocked: what failed and what lifts it (nothing is held).
fn startup_blocked_notice(error: &str) -> String {
    format!("Startup blocked: {error} — /new, /resume or /reload can fix it; prompts are not sent until then")
}

/// After the first frame: `trust/resolve` plugins and the configured default settle the trust
/// decision ([`Host::settle_trust`]); when nothing does and the default is to ask, the overlay.
async fn settle_and_ask_trust(host: &std::sync::Arc<Host>) -> Result<()> {
    if host.settle_trust().await? {
        ask_trust(host).await?;
    }
    Ok(())
}

async fn ask_trust(host: &std::sync::Arc<Host>) -> Result<()> {
    use mare_host::TrustChoice;
    let cwd = host.cwd.display().to_string();
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    // the same `~` + middle-elision rule as the welcome line and the status bar
    let shown = mare_shared::style::display_path(&cwd, &home, 56);
    let mut body = vec![shown, String::new()];
    let resources = mare_config::trust::summarize(&host.cwd);
    if resources.is_empty() {
        // a git repository without project resources (Codex onboarding): the question is about
        // the permission preset sessions here start with
        body.push(
            "Untrusted folders start each session read-only: edits and commands ask first. \
             Trusting applies from the next session."
                .to_string(),
        );
    } else {
        body.push("This folder contains project resources:".to_string());
        for (cat, n) in resources {
            let cat = match (n, cat) {
                (1, "plugins") => "plugin",
                (1, "skills") => "skill",
                (1, "prompt templates") => "prompt template",
                (1, "system prompt files") => "system prompt file",
                (_, c) => c,
            };
            body.push(format!("  • {n} {cat}"));
        }
        body.push(String::new());
        body.push("mare works without trusting it; these resources just don't load.".to_string());
    }
    let item = |label: &str, detail: &str| SelectItem {
        label: label.into(),
        detail: Some(detail.into()),
        ..Default::default()
    };
    let items = vec![
        item("Trust and load", "remember for this folder"),
        item("Don't trust", "remember; never load them"),
        item("Not now", "don't load them this time; ask again next time"),
    ];
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sent = host.ui.send(mare_shared::ui::UiCmd::Select {
        title: "Trust this folder?".into(),
        items,
        selected: 0,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body,
        vim: false,
        highlight: None,
        reply: tx,
        token: 0,
    });
    let choice = match if sent { rx.await.ok().flatten() } else { None } {
        Some(r) if r.index == 0 => TrustChoice::Trust,
        Some(r) if r.index == 1 => TrustChoice::DontTrust,
        _ => TrustChoice::NotNow,
    };
    host.answer_trust(choice).await
}

pub async fn run(
    opts: HostOptions,
    initial_prompt: Option<String>,
    startuptime: Option<std::path::PathBuf>,
) -> Result<i32> {
    let ui = UiShared::new();
    // links and images by environment until the startup probe answers (SPEC §6.5.1 / §6.5.3)
    {
        let env = |k: &str| std::env::var(k).ok();
        ui.theme.write().unwrap().md.osc8 = hyperlinks_by_env(&env);
        mare_tui::image::set_protocol(image_protocol(&opts.config, &env, None));
    }
    let (tx, mut ui_rx) = mpsc::unbounded_channel();
    *ui.tx.write().unwrap() = Some(tx);
    // the terminal is opened here and kept until the TUI ends (raw mode, size, input)
    tty::open()?;
    let (w, h) = tty::size().unwrap_or((100, 40));
    // plugins lay out at the width the core draws at (the tmux / screen margin taken off)
    let margin = mare_tui::termcaps::line_end_margin(&|k| std::env::var(k).ok());
    ui.width.store(w.saturating_sub(margin as u16).max(1), std::sync::atomic::Ordering::Relaxed);
    ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
    // the width rule from the environment until the probe's mode 2027 answer refines it
    mare_shared::style::set_width_method(mare_tui::termcaps::width_method(&|k| std::env::var(k).ok(), None));

    let opts_perf = opts.config.get("perf").cloned().unwrap_or_else(|| serde_json::json!({}));
    let guard = TermGuard::enter()?;
    // stdout/stderr writes from inside mare (plugin `print`, libraries, inherited child stdio)
    // are captured from here on and committed above the live area (SPEC §6.4.1 外部输出)
    mare_tui::capture::start();
    // project trust still undecided: the overlay comes after the first frame (SPEC §3.3)
    let (waiting_tx, mut waiting_rx) = oneshot::channel();
    let startup = Host::with_ui_first_frame(opts, ui.clone(), waiting_tx);
    tokio::pin!(startup);
    let mut boot_input: Option<StartupInput> = None;
    let mut boot_events: Option<tty::Events> = None;
    let mut boot_progress: Option<mpsc::UnboundedReceiver<String>> = None;
    let mut waiting_notice = true;
    let terminate = crate::signals::terminate();
    tokio::pin!(terminate);
    let host = loop {
        tokio::select! {
            result = &mut startup => {
                match result {
                    Ok(host) => break host,
                    Err(e) => { drop(guard); return Err(e); }
                }
            }
            notice = &mut waiting_rx, if waiting_notice => {
                waiting_notice = false;
                if let Ok(mare_host::InstallStart { shown, progress }) = notice {
                    boot_progress = Some(progress);
                    let mut input = StartupInput::new(w, h, margin);
                    input.render(&ui);
                    mare_shared::profile::mark("first frame");
                    boot_events = Some(tty::events()?);
                    boot_input = Some(input);
                    // The first frame must have reached the terminal before git can start.
                    mare_tui::out::drained().await;
                    if std::env::var_os("MARE_PROFILE_STARTUP_EXIT").is_some()
                        && let Some(path) = &startuptime
                    {
                        std::fs::write(path, mare_shared::profile::render())?;
                        drop(guard);
                        return Ok(0);
                    }
                    let _ = shown.send(());
                }
            }
            line = async {
                match boot_progress.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if boot_progress.is_some() => {
                match line {
                    Some(line) => {
                        if let Some(input) = boot_input.as_mut() {
                            input.progress = Some(line);
                            input.render(&ui);
                        }
                    }
                    None => boot_progress = None,
                }
            }
            event = async {
                match boot_events.as_mut() {
                    Some(events) => events.next().await,
                    None => std::future::pending().await,
                }
            }, if boot_events.is_some() => {
                match event {
                    Some(Ok(event)) => {
                        let input = boot_input.as_mut().expect("startup input exists");
                        if !input.handle(event) { drop(guard); return Ok(0); }
                        input.render(&ui);
                    }
                    Some(Err(_)) | None => { drop(guard); return Ok(0); }
                }
            }
            _ = &mut terminate => { drop(guard); return Ok(0); }
        }
    };
    // a config file failed: its dialog comes before the main UI (SPEC §3.6 part five)
    let boot_renderer = boot_input.as_mut().map(|i| &mut i.renderer);
    if !crate::startup_error::before_ui(&host, &ui, boot_renderer, boot_events.as_mut()).await? {
        drop(guard);
        return Ok(2);
    }
    // sudo prompts come back to the TUI's masked input box (SPEC §6.8)
    mare_shared::profile::mark("host ready");
    // askpass (sudo prompts) and the peer socket write files and bind sockets — tens of ms on
    // macOS — so they start right after the first frame (below), not before it (SPEC §3.2.1)
    #[cfg(unix)]
    let mut _askpass: Option<crate::askpass::Guard> = None;
    // keymap comes entirely from Lua (mare.keymap.set — defaults included); later changes
    // arrive as UiCmd::Bind / Unbind
    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    let had_boot_frame = boot_input.is_some();
    let (w, h) = boot_input.as_ref().map(|input| (input.width, input.height)).unwrap_or((w, h));
    ui.width.store(w.saturating_sub(margin as u16).max(1), std::sync::atomic::Ordering::Relaxed);
    ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
    let mut app = App::new(host.clone(), ui.clone(), app_tx, w, h);
    if let Some(input) = boot_input {
        // what was typed on the install screen stays in the input box (nothing was sent)
        app.editor = input.editor;
        app.renderer = input.renderer;
    }
    app.renderer.height = h as usize;
    app.margin = margin;
    app.width = app.layout_width(w) as usize;
    mare_shared::profile::mark("app state");
    // one short line per startup failure (SPEC §3.3, §3.6); the tracebacks are in /plugins
    for (p, level) in host.startup_notices() {
        app.push_notice((p, level.into(), Instant::now()));
    }
    // ambiguous bindings are a configuration error, reported at load (SPEC §8.1 part two)
    for m in app.ambiguous_keys() {
        host.kernel.add_problem(m.clone());
        app.push_notice((m, "error".into(), Instant::now()));
    }
    // the command-line prompt goes once trust and session startup finish after the first frame
    if let Some(prompt) = initial_prompt {
        app.startup_prompt(prompt);
    }

    // created after the first frame: the terminal background query (OSC 11) must finish before
    // anything else reads the tty, and must not delay the first frame (SPEC §3.2.1, §6.3.1)
    let mut events: Option<tty::Events> = boot_events;
    let mut esc_join = mare_tui::term_input::EscJoin::default();
    let mut bg_query: Option<tokio::task::JoinHandle<ProbeReply>> = None;
    // frame scheduling: ≤ 60 fps, input renders at once, backpressure from the write exit, the
    // timed (animation) redraw slows when idle or unfocused (SPEC §6.4.1 / §6.7)
    let mut sched = mare_tui::schedule::Schedule::new(Instant::now());
    let mut anim_at = Instant::now();
    let mut urgent = false;
    let mut dirty = true;
    let mut ready_sent = false;
    let mut gc_done = false;
    // width rules appended in init.lua (`char_widths`)
    if let Some(list) = host.kernel.config().get("char_widths").and_then(|v| v.as_array().cloned()) {
        let ranges = list
            .iter()
            .filter_map(|e| {
                let w = e.get("width")?.as_u64()? as u8;
                if let Some(c) = e.get("char").and_then(|c| c.as_str()).and_then(|c| c.chars().next()) {
                    return Some((c as u32, c as u32, w));
                }
                Some((e.get("from")?.as_u64()? as u32, e.get("to")?.as_u64()? as u32, w))
            })
            .collect();
        mare_shared::style::set_width_overrides(ranges);
    }
    if let Some(list) = host.kernel.config().get("key_conflicts").and_then(|v| v.as_array().cloned()) {
        for e in list {
            let s = |k: &str| e.get(k).and_then(|v| v.as_str()).map(str::to_string);
            if let Some(key) = s("key") {
                app.conflict_table.push(mare_tui::keyconflict::Entry {
                    key,
                    terminal: s("terminal").unwrap_or_else(|| "any".into()),
                    by: s("by").unwrap_or_else(|| "the terminal or OS".into()),
                    fix: s("fix").unwrap_or_else(|| "rebind it in mare".into()),
                });
            }
        }
    }
    if let Some(b) = host.kernel.config().get("paste_burst").and_then(|v| v.as_bool()) {
        app.burst_enabled = b;
    }
    if let Some(n) = opts_perf.get("highlight_cache").and_then(|v| v.as_u64()) {
        mare_tui::highlight::set_cache_capacity(n as usize);
    }
    // render caches (SPEC §6.7 cache table): `perf = { markdown_cache, wrap_cache, preview_cache }`
    for c in [&mare_tui::render::cache::MARKDOWN, &mare_tui::render::cache::WRAP, &mare_tui::render::cache::PREVIEW] {
        if let Some(n) = opts_perf.get(format!("{}_cache", c.name())).and_then(|v| v.as_u64()) {
            c.set_capacity(n as usize);
        }
    }
    // MARE_FRAME_LOG=<file>: one render duration (µs) per line, for `just bench`
    let mut frame_log = std::env::var_os("MARE_FRAME_LOG").and_then(|p| std::fs::File::create(p).ok());
    let mut input_closed = false;
    // SIGTERM / SIGHUP: leave through the normal quit path (terminal restored, app/shutdown)
    // UI output queued while plugins loaded (welcome line, widgets, status) belongs in the very
    // first frame, not one frame-interval later
    while let Ok(c) = ui_rx.try_recv() {
        app.handle_cmd(c);
    }
    loop {
        // frames wait while the startup probe is in flight: its cursor-position reply must match
        // the live-area row the cursor was on when the query was queued
        if dirty && bg_query.is_none() && sched.can_draw(Instant::now(), urgent, mare_tui::out::busy()) {
            let t0 = Instant::now();
            app.render();
            let took = t0.elapsed();
            if let Some(f) = frame_log.as_mut() {
                let _ = writeln!(f, "{}", took.as_micros());
            }
            if took > mare_tui::schedule::FRAME {
                // slow-frame ring for /profile (jcode TUI_SLOW_FRAME)
                mare_shared::profile::slow_frame(took, app.frame_summary());
            }
            sched.drawn(Instant::now());
            // captured output beyond this frame's 8 lines goes out in the next frames
            dirty = mare_tui::capture::pending() > 0;
            urgent = false;
            if !ready_sent {
                // first frame drawn: startup-to-input ends here (SPEC §3.2.1 phase 3)
                ready_sent = true;
                app.reflow.initial(app.width);
                app.warn_key_conflicts();
                mare_shared::profile::mark(if had_boot_frame { "application frame" } else { "first frame" });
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
                // Trust and session restoration complete before dispatching buffered input.
                let h = host.clone();
                let ready_tx = app.app_tx.clone();
                tokio::task::spawn_local(async move {
                    if let Err(error) = settle_and_ask_trust(&h).await {
                        let _ = ready_tx.send(AppMsg::StartupFailed(format!("{error:#}"), StartupFailure::Trust));
                        return;
                    }
                    h.emit_json("app/ready", serde_json::json!({})).await;
                    if let Some(error) = crate::headless::resume_error(&h).await {
                        let _ = ready_tx.send(AppMsg::StartupFailed(error, StartupFailure::Resume));
                        return;
                    }
                    let _ = ready_tx.send(AppMsg::StartupReady);
                    tokio::task::yield_now().await;
                    mare_shared::profile::mark("ui/ready");
                    h.emit_json("ui/ready", serde_json::json!({})).await;
                });
                tokio::task::spawn_blocking(mare_tui::highlight::preload);
                // flavor = "auto": ask the terminal for its background (dark / light theme) on a
                // blocking thread — the loop keeps drawing; the key reader starts when it's done
                // one probe after the first frame (never before it): OSC 11 background for
                // flavor = "auto", DECRQM 2026/2027 + XTGETTCAP on known terminals, the kitty
                // keyboard flags query, the cursor position; fenced by DA1. The query goes out
                // through the write exit; replies are read on a blocking thread, and the key
                // reader starts when it's done (keys typed meanwhile are replayed)
                let flavor = host.kernel.config().get("flavor").and_then(|v| v.as_str()).map(str::to_string);
                let osc11 = flavor.as_deref().unwrap_or("auto") == "auto";
                // (Unix: written through the write exit and read from stdin; Windows: the same
                // query written and read through the console handles — see below)
                if events.is_some() {
                    app.publish_caps(&Default::default());
                } else if cfg!(unix)
                    && std::env::var_os("MARE_NO_TERM_PROBE").is_none()
                    && std::env::var_os("MARE_NO_OSC11").is_none()
                {
                    let wl = mare_tui::term_input::query_whitelisted(&|k| std::env::var(k).ok());
                    mare_tui::out::write_own(mare_tui::term_input::probe_query(osc11, wl));
                    bg_query = Some(tokio::task::spawn_blocking(read_probe));
                } else if cfg!(windows)
                    && std::env::var_os("MARE_NO_TERM_PROBE").is_none()
                    && std::env::var_os("MARE_NO_OSC11").is_none()
                {
                    // Windows: the same probe (background, DECRQM, kitty keyboard flags, cursor
                    // position, DA1) through the raw console handles (Codex terminal_probe
                    // Windows path), before the key reader starts so the replies aren't read as
                    // keys; a console that doesn't answer OSC 11 has its color table
                    let wl = mare_tui::term_input::query_whitelisted(&|k| std::env::var(k).ok());
                    let query = mare_tui::term_input::probe_query(osc11, wl);
                    bg_query = Some(tokio::task::spawn_blocking(move || {
                        let buf = mare_tui::winprobe::probe(&query, Duration::from_millis(100)).unwrap_or_default();
                        let rgb = mare_tui::term_input::parse_osc11(&String::from_utf8_lossy(&buf))
                            .or_else(|| if osc11 { mare_tui::winprobe::console_background() } else { None });
                        let typed = mare_tui::term_input::strip_replies(&buf);
                        (rgb, mare_tui::term_input::parse_probe(&buf), typed)
                    }));
                } else {
                    app.publish_caps(&Default::default());
                    events = tty::events().ok();
                }
                if let Some(path) = startuptime.clone() {
                    let exit_after = std::env::var_os("MARE_PROFILE_STARTUP_EXIT").is_some();
                    let tx = ui.tx.read().unwrap().clone();
                    tokio::task::spawn_local(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = std::fs::write(&path, mare_shared::profile::render());
                        // `mare --profile-startup`: measured, now leave
                        if exit_after && let Some(tx) = tx {
                            let _ = tx.send(UiCmd::Exit);
                        }
                    });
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
        // idle housekeeping: one full Lua GC shortly after activity stops (SPEC §6.7; caches are
        // bounded, so there is no hibernation — SPEC lists it as not adopted)
        sched.set_focused(ui.focused.load(std::sync::atomic::Ordering::Relaxed));
        let idle = sched.idle_for(Instant::now());
        if !gc_done && app.working.is_none() && idle > Duration::from_secs(3) {
            gc_done = true;
            let _ = host.lua().gc_collect();
        }
        let animating = app.animating() || !app.notices.is_empty();
        let writer_busy = mare_tui::out::busy();
        let redraw_in = sched.frame_delay(Instant::now());
        let reflow_next = if app.transcript.is_none() { app.reflow.next() } else { None };
        let reflow_pending = reflow_next.is_some();
        let reflow_at = reflow_next.unwrap_or_else(Instant::now);
        let esc_at = esc_join.deadline();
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
                            let now = Instant::now();
                            sched.activity(now);
                            anim_at = anim_at.min(now + mare_tui::schedule::ANIMATE);
                            urgent = true;
                            gc_done = false;
                            for k in esc_join.push(k, now) {
                                app.handle_key(k);
                            }
                        }
                        // a terminal's reply to a query (CSI / OSC / DCS) is no input
                        Some(Ok(reply)) if reply.is_escape() => {}
                        Some(Ok(other)) => {
                            for k in esc_join.flush() {
                                app.handle_key(k);
                            }
                            handle_event(&mut app, &ui, other)
                        }
                        // EOF or EIO on stdin: the terminal is gone (a hangup without SIGHUP) —
                        // quit as on SIGHUP (no liveness polling, SPEC §6.4.1)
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
                let (rgb, probe, typed) = res.unwrap_or_default();
                // the live area's absolute position (scroll-region insertion), sync output,
                // truecolor, kitty keyboard (enabled only now that the terminal answered)
                if let Some(row) = probe.cursor_row {
                    app.renderer.anchor(row);
                }
                if probe.sync == Some(false) {
                    app.renderer.caps.sync = false;
                }
                if probe.truecolor == Some(true) && app.renderer.color != ColorMode::NoColor {
                    app.renderer.color = ColorMode::TrueColor;
                }
                if probe.kitty.is_some() {
                    guard.enable_kitty();
                }
                app.publish_caps(&probe);
                dirty = true;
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
                events = tty::events().ok();
            }
            Some(cmd) = ui_rx.recv() => {
                let now = Instant::now();
                sched.activity(now);
                anim_at = anim_at.min(now + mare_tui::schedule::ANIMATE);
                gc_done = false;
                app.handle_cmd(cmd);
                while let Ok(c) = ui_rx.try_recv() {
                    app.handle_cmd(c);
                }
                dirty = true;
            }
            Some(msg) = app_rx.recv() => {
                match msg {
                    AppMsg::StartupReady => app.startup_ready(),
                    AppMsg::StartupFailed(error, kind) => app.startup_failed(error, kind),
                    AppMsg::StartupRecovered => app.startup_recovered(),
                    AppMsg::PendingApprovals(l) => app.pending_approvals.set(l),
                    AppMsg::SetEditor(text) => app.editor.set_text(&text),
                    AppMsg::Caps(caps) => app.apply_caps(caps),
                    AppMsg::CommitReady(id, lines) => app.commit_ready(id, lines),
                    AppMsg::Completions(seq, items) => {
                        if seq == app.completion_seq {
                            app.completion = if items.is_empty() { None } else { Some(Completion { items, selected: 0 }) };
                        }
                    }
                }
                dirty = true;
            }
            // resize reflow: rebuild committed history at the settled width, then repaint once
            // more (deferred while the Ctrl+T transcript owns the alternate screen)
            _ = tokio::time::sleep_until(reflow_at.into()), if reflow_pending => {
                let now = Instant::now();
                match app.reflow.take_due(now, app.width) {
                    Some(mare_tui::reflow::Due::Rebuild) => app.rebuild_history(),
                    Some(mare_tui::reflow::Due::Repaint) => app.renderer.erase(),
                    None => {}
                }
                dirty = true;
            }
            // a lone ESC that no sequence followed: now it's the Esc key
            _ = tokio::time::sleep_until(esc_at.unwrap_or_else(Instant::now).into()), if esc_at.is_some() => {
                for k in esc_join.flush() {
                    app.handle_key(k);
                }
                urgent = true;
                dirty = true;
            }
            _ = tokio::time::sleep_until(anim_at.into()), if animating => {
                app.frame = app.frame.wrapping_add(1);
                dirty = true;
                let now = Instant::now();
                // reduce_motion: nothing animates; the working line's elapsed seconds still tick
                anim_at = if app.reduce_motion {
                    now + Duration::from_secs(1)
                } else {
                    now + sched.animation_interval(now, app.working.is_some())
                };
            }
            _ = mare_tui::capture::arrived() => {
                dirty = true;
            }
            // a picture finished preprocessing: the next frame draws it in its reserved rows
            _ = mare_tui::image::ready() => {
                dirty = true;
            }
            // backpressure: the previous frame is still being written — wait for the writer
            _ = mare_tui::out::drained(), if dirty && writer_busy => {}
            _ = tokio::time::sleep(redraw_in), if dirty && !writer_busy && bg_query.is_none() => {}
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
        let mut commit: Vec<Line> =
            mare_tui::capture::take_all().iter().map(|t| mare_shared::ansi::sgr_line(t, theme.fg("dim"))).collect();
        commit.extend(app.drain_held());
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
    let hint = resume_hint(&host).await;
    drop(guard);
    let h2 = host.clone();
    // plugins' exit hooks get up to 2s each during app/shutdown; leave them room
    let _ = tokio::time::timeout(Duration::from_secs(4), async move { h2.shutdown().await }).await;
    if let Some(h) = hint {
        println!("{h}");
    }
    Ok(0)
}

/// The line printed on exit (Claude Code "Resume this session with: claude --resume <id>",
/// Codex, Kimi): only for a session that is on disk — nothing for `--no-session` or a session
/// that never got a message.
async fn resume_hint(host: &Host) -> Option<String> {
    let s = host.service_table("session")?;
    let info = s.get::<mlua::Function>("info").ok()?;
    let mlua::Value::Table(t) = info.call_async::<mlua::Value>((s, mlua::Value::Nil)).await.ok()? else {
        return None;
    };
    let path = t.get::<Option<String>>("path").ok().flatten()?;
    if t.get::<Option<bool>>("ephemeral").ok().flatten().unwrap_or(false) || !std::path::Path::new(&path).exists() {
        return None;
    }
    let id = t.get::<Option<String>>("id").ok().flatten()?;
    Some(format!("Resume this session with: mare -r {id}"))
}

/// In-process driver for the TUI e2e tests (SPEC §8 "TUI 端到端测试", main layer; after Codex
/// `tui/src/test_backend.rs` and pi `packages/tui/test/virtual-terminal.ts`): the real [`App`]
/// with its host, fed key / paste / resize events, its frames captured from the write exit
/// ([`mare_tui::out::capture`]) instead of a terminal. The test feeds those bytes into a virtual
/// terminal (vt100) and asserts on the screen. Not a public API.
pub mod testkit {
    use super::*;

    pub struct Vt {
        app: App,
        ui: Arc<UiShared>,
        ui_rx: mpsc::UnboundedReceiver<UiCmd>,
        app_rx: mpsc::UnboundedReceiver<AppMsg>,
        pub host: Arc<Host>,
        started: bool,
        taps: mpsc::Receiver<mare_kernel::TapEvent>,
        turns_ended: usize,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Vt {
        /// Start the host (plugins, init.lua) and the app for a `w`×`h` terminal whose cursor
        /// sits at the top-left (the live area is anchored there, so commits go through the
        /// scroll region like on a real terminal that answered the startup probe).
        // the guard serializes tests that share the process-global write exit; each
        // #[tokio::test] has its own runtime thread, so waiting on it blocks nothing else
        #[allow(clippy::await_holding_lock)]
        pub async fn new(opts: HostOptions, w: u16, h: u16) -> Result<Self> {
            // the write exit and render state are process-global
            let lock = mare_tui::out::test_lock();
            let _ = mare_tui::out::capture(true);
            let ui = UiShared::new();
            let (tx, ui_rx) = mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx);
            ui.width.store(w, std::sync::atomic::Ordering::Relaxed);
            ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
            let host = Host::with_ui(opts, ui.clone()).await?;
            let (tap_tx, taps) = mpsc::channel(mare_kernel::TAP_CAPACITY);
            host.kernel.add_tap(tap_tx);
            let (app_tx, app_rx) = mpsc::unbounded_channel();
            let mut app = App::new(host.clone(), ui.clone(), app_tx, w, h);
            app.renderer.anchor(0);
            // keys arrive here at machine speed but are typed keys, never a paste (pastes go
            // through `paste`): the unbracketed-paste heuristic (on by default on Windows) would
            // read every typed line + Enter as a pasted newline. Its timing has its own tests
            // (`mare_tui::paste`)
            app.burst_enabled = false;
            Ok(Self { app, ui, ui_rx, app_rx, host, started: false, taps, turns_ended: 0, _lock: lock })
        }

        /// Run queued UI commands and app messages, let Lua tasks progress, and draw one frame.
        /// The first call also does what `run` does after its first frame (`app/ready`, caps).
        pub async fn frame(&mut self) {
            for _ in 0..4 {
                self.drain();
                tokio::task::yield_now().await;
            }
            self.app.render();
            if !self.started {
                self.started = true;
                self.app.reflow.initial(self.app.width);
                self.app.publish_caps(&Default::default());
                let h = self.host.clone();
                let tx = self.app.app_tx.clone();
                tokio::task::spawn_local(async move {
                    if let Err(error) = settle_and_ask_trust(&h).await {
                        let _ = tx.send(AppMsg::StartupFailed(format!("{error:#}"), StartupFailure::Trust));
                        return;
                    }
                    h.emit_json("app/ready", serde_json::json!({})).await;
                    if let Some(error) = crate::headless::resume_error(&h).await {
                        let _ = tx.send(AppMsg::StartupFailed(error, StartupFailure::Resume));
                        return;
                    }
                    let _ = tx.send(AppMsg::StartupReady);
                    h.emit_json("ui/ready", serde_json::json!({})).await;
                });
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                    self.drain();
                }
                self.drain();
                self.app.render();
            }
        }

        /// How many agent runs have ended (`agent/end`) so far.
        pub fn turns_ended(&mut self) -> usize {
            while let Ok(ev) = self.taps.try_recv() {
                if ev.name == "agent/end" {
                    self.turns_ended += 1;
                }
            }
            self.turns_ended
        }

        fn drain(&mut self) {
            while let Ok(c) = self.ui_rx.try_recv() {
                self.app.handle_cmd(c);
            }
            while let Ok(msg) = self.app_rx.try_recv() {
                match msg {
                    AppMsg::StartupReady => self.app.startup_ready(),
                    AppMsg::StartupFailed(error, kind) => self.app.startup_failed(error, kind),
                    AppMsg::StartupRecovered => self.app.startup_recovered(),
                    AppMsg::PendingApprovals(l) => self.app.pending_approvals.set(l),
                    AppMsg::SetEditor(text) => self.app.editor.set_text(&text),
                    AppMsg::Caps(caps) => self.app.apply_caps(caps),
                    AppMsg::CommitReady(id, lines) => self.app.commit_ready(id, lines),
                    AppMsg::Completions(seq, items) => {
                        if seq == self.app.completion_seq {
                            self.app.completion =
                                if items.is_empty() { None } else { Some(Completion { items, selected: 0 }) };
                        }
                    }
                }
            }
        }

        /// Bytes written to the terminal since the last call.
        pub fn output(&mut self) -> Vec<u8> {
            mare_tui::out::capture(true)
        }

        pub fn key(&mut self, k: KeyEvent) {
            self.app.handle_key(k);
        }

        pub fn type_str(&mut self, s: &str) {
            for c in s.chars() {
                let code = if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) };
                self.app.handle_key(KeyEvent::new(code, Modifiers::NONE));
            }
        }

        pub fn paste(&mut self, s: &str) {
            handle_event(&mut self.app, &self.ui, Event::Paste(s.to_string()));
        }

        /// Resize and run the debounced reflow to completion at once (the debounce itself is
        /// covered by `mare_tui::reflow`'s own tests).
        pub fn resize(&mut self, w: u16, h: u16) {
            let size = mare_tui::tty::WindowSize { cols: w, rows: h, pixel_width: None, pixel_height: None };
            handle_event(&mut self.app, &self.ui, Event::WindowResized(size));
            let later = Instant::now() + Duration::from_secs(5);
            while let Some(due) = self.app.reflow.take_due(later, self.app.width) {
                match due {
                    mare_tui::reflow::Due::Rebuild => self.app.rebuild_history(),
                    mare_tui::reflow::Due::Repaint => self.app.renderer.erase(),
                }
            }
        }

        /// Startup (trust, `app/ready`, the -c / --resume session) hasn't finished yet.
        pub fn starting(&self) -> bool {
            self.app.starting
        }

        /// The editor's current text.
        pub fn editor_text(&self) -> String {
            self.app.editor.raw_text().clone()
        }

        pub fn quit_requested(&self) -> bool {
            self.app.quit
        }

        pub fn busy(&self) -> bool {
            self.app.working.is_some()
        }

        /// Transcript blocks still in the live area (not yet committed to the scrollback).
        pub fn live_blocks(&self) -> usize {
            self.app.blocks.len() - self.app.committed
        }

        /// The line `run` prints on exit (`Resume this session with: mare -r <id>`), if any.
        pub async fn resume_hint(&self) -> Option<String> {
            super::resume_hint(&self.host).await
        }

        /// Paste-burst detection on or off (the constructor turns it off: keys arrive here at
        /// machine speed, which is paste speed).
        pub fn set_paste_burst(&mut self, on: bool) {
            self.app.burst_enabled = on;
        }

        /// Drop the time-based notice cards (they expire on a timer; snapshots must not depend
        /// on how long a frame took).
        pub fn dismiss_notices(&mut self) {
            self.app.notices.clear();
        }
    }

    /// The `TERM=dumb` plain frontend in-process: `input` is what the user types (lines), the
    /// result is everything printed. Ends when the input is used up and the host is idle.
    pub async fn plain_session(opts: HostOptions, width: u16, input: &str) -> Result<String> {
        let ui = UiShared::new();
        let (tx, rx) = mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        ui.width.store(width, std::sync::atomic::Ordering::Relaxed);
        let host = Host::with_ui(opts, ui.clone()).await?;
        let mut out = Vec::new();
        crate::plain::drive(host.clone(), ui, rx, input.as_bytes(), &mut out, None, false).await;
        host.shutdown().await;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    impl Vt {
        /// A mouse event at a screen cell (0-based column, row).
        pub fn mouse(&mut self, kind: mare_tui::tty::MouseEventKind, column: u16, row: u16) {
            let ev = mare_tui::tty::MouseEvent { kind, column, row, modifiers: Modifiers::NONE };
            handle_event(&mut self.app, &self.ui, Event::Mouse(ev));
        }

        /// Whether select mode (mouse reporting) is on.
        pub fn selecting(&self) -> bool {
            self.app.select.is_some()
        }

        /// Run a keymap action as its key would.
        pub fn action(&mut self, a: &str) {
            self.app.run_action(a);
        }
    }

    impl Drop for Vt {
        fn drop(&mut self) {
            let _ = mare_tui::out::capture(false);
        }
    }
}
