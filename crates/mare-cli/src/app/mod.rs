//! Interactive TUI frontend. Owns the terminal, the transcript blocks, widgets, status bar,
//! editor and modals; plugins drive it through `mare.ui` commands.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use mare_tui::tty::{self, Event, KeyCode, KeyEvent, KeyEventKind, Modifiers};
use tokio::sync::{mpsc, oneshot};

use mare_host::{Host, HostOptions};
use mare_shared::bindings::{Keymap, Layer};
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

mod constructor;
mod event_loop;
mod input;
mod startup;
mod term;
/// In-process driver for the TUI e2e tests (SPEC §8 "TUI 端到端测试", main layer; after Codex
/// `tui/src/test_backend.rs` and pi `packages/tui/test/virtual-terminal.ts`): the real [`App`]
/// with its host, fed key / paste / resize events, its frames captured from the write exit
/// ([`mare_tui::out::capture`]) instead of a terminal. The test feeds those bytes into a virtual
/// terminal (vt100) and asserts on the screen. Not a public API.
pub mod testkit;
mod view;

pub use event_loop::run;
use event_loop::{handle_event, resume_hint};
use startup::trust::settle_and_ask_trust;
pub(crate) use term::term_guard::{hand_off_terminal, take_back_terminal};
use view::block::Block;
use view::lua_components::SelectFrame;
use view::modal::Modal;
use view::scrollback::HeldCommit;
pub(crate) use view::select_filter::{filter_items, skip_headers};
use view::selection::Selection;
use view::transcript::{TranscriptCache, TranscriptSearch};

/// Two Ctrl+C presses within this window exit (SPEC §6.8.1: pi, Kimi, jcode, Claude Code).
const QUIT_WINDOW: Duration = Duration::from_secs(2);
const QUIT_HINT: &str = "Press Ctrl+C again to exit";
const STOP_HINT: &str = "stopping… (Ctrl+C again to force)";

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
}

/// Why startup was blocked, which decides what lifts the block: a `-c` / `--resume` that found
/// no session lifts with a new or loaded session (`/new`, `/resume`), a failed trust / project
/// configuration with a successful `/reload`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFailure {
    Trust,
    Resume,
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
    status: BTreeMap<(String, i64, String), (Node, bool)>,
    working: Option<(String, Option<String>, Instant, bool)>,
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
    keymap: Keymap,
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
    /// the transcript shows the terminal cursor (an input modal over it)
    tcursor: bool,
    /// plugin-supplied transcript content (mare.ui.transcript) shown instead of the blocks
    transcript_src: Option<(String, Node)>,
    /// the plugin view's own header keys (`ui.transcript(t, node, { keys })`)
    transcript_keys: Vec<mare_shared::ui::ViewKey>,
    editor_prompt: String,
    editor_placeholder: Option<String>,
    editor_busy_placeholder: Option<String>,
    /// shell mode's look; set by the plugin that owns it, `None` = no shell mode
    shell_style: Option<mare_shared::ui::ShellStyle>,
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
    /// `mare.ui.Working:render`'s last node, by what it was asked for
    working_cache: std::cell::RefCell<Option<(String, Option<Node>)>>,
    frame_cache: std::cell::RefCell<Option<(String, Option<SelectFrame>)>>,
    confirm_cache: std::cell::RefCell<Option<(String, Option<Vec<Line>>)>>,
    /// select mode (SPEC §6.5): mouse reporting on, a drag in the live area selects text and
    /// releasing copies it through the clipboard primitive (OSC 52 included)
    select: Option<Selection>,
    /// the last drawn live area and its screen top (1-based), kept only in select mode
    sel_live: Vec<Line>,
    sel_top: usize,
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

    /// The animation frame to draw ([`STATIC_FRAME`] under `reduce_motion`).
    fn anim_frame(&self) -> usize {
        if self.reduce_motion { STATIC_FRAME } else { self.frame }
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

    /// The interrupted work hasn't stopped yet (SPEC §6.8.1 row 4): its working line is still
    /// up, or a process tree is still being stopped.
    fn stopping(&self) -> bool {
        self.interrupted.is_some() && (self.working.is_some() || mare_binding::stopping::active())
    }

    fn dispatch(&mut self, text: String, images: Vec<serde_json::Value>) {
        let h = self.host.clone();
        tokio::task::spawn_local(async move { h.submit_with(&text, images).await });
    }

    /// The width layout uses for a terminal `w` cells wide (the tmux / screen margin taken off).
    fn layout_width(&self, w: u16) -> u16 {
        w.saturating_sub(self.margin as u16).max(1)
    }
}
