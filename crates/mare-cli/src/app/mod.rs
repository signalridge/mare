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
use mare_shared::bindings::Keymap;
use mare_shared::style::*;
use mare_shared::ui::{BlockPatch, Dismissed, Node, SelectItem, SelectReply, SelectTab, UiCmd, UiShared};
use mare_tui::editor::{Editor, EditorAction, EditorRenderOpts};
use mare_tui::frame;
use mare_tui::keys::key_to_string;
use mare_tui::markdown::StreamingMarkdown;
use mare_tui::render::{STATIC_FRAME, render_node};
use mare_tui::term::Renderer;
#[cfg(unix)]
use mare_tui::term_input::parse_osc11;
use mare_tui::term_input::{decode_events, is_dark};

mod constructor;
mod editor_bridge;
mod event_loop;
mod input;
mod startup;
mod term;
/// In-process driver for the TUI e2e tests: the real [`App`]
/// with its host, fed key / paste / resize events, its frames captured from the write exit
/// ([`mare_tui::out::capture`]) instead of a terminal. The test feeds those bytes into a virtual
/// terminal (vt100) and asserts on the screen. Not a public API.
#[cfg(any(test, feature = "test-support"))]
pub mod testkit;
mod view;
mod web;

use editor_bridge::SharedEditor;
#[cfg(any(test, feature = "test-support"))]
use event_loop::handle_event;
pub(crate) use event_loop::resume_hint;
pub use event_loop::run;
use input::completion::{CompletionItem, CompletionState};
use input::paste::{ClipboardPaste, ClipboardReader, PasteQueue, PasteTarget, read_clipboard};
use input::prompt_history::PromptHistory;
use mare_shared::ui::EditorBridge;
use startup::gate::StartupGate;
pub(crate) use startup::trust::settle_and_ask_trust;
pub(crate) use term::term_guard::{hand_off_terminal, reclaim_terminal_for_exit, take_back_terminal};
use view::block::{Block, Expand};
use view::fullscreen::FullscreenState;
use view::modal::Modal;
use view::notices::Notices;
use view::scrollback::HeldCommit;
use view::select_filter::SelectFilterCache;
pub(crate) use view::select_filter::{filter_items, skip_unselectable};
use view::selection::SelectMode;
use view::transcript::TranscriptView;

/// Two Ctrl+C presses within this window exit.
const QUIT_WINDOW: Duration = Duration::from_secs(2);
/// Wait this long after the last editor typing activity before popping an incoming approval modal
/// Typing idle threshold before resetting burst state.
const PROMPT_TYPING_IDLE_DELAY: Duration = Duration::from_secs(1);

enum AppMsg {
    Completions(u64, Vec<CompletionItem>, Option<(u64, String)>),
    SetEditor(String),
    /// the `ui/caps` waterfall's result for the given sequence (`None` if conversion failed or
    /// the listener did not return an object)
    Caps(u64, Option<serde_json::Value>),
    /// OS accessibility probe result (screen reader / system reduce-motion)
    A11y(mare_binding::platform::A11yPrefs),
    /// a held commit came back from `ui/commit-before` (None: keep the original lines)
    CommitReady(u64, Option<Vec<String>>),
    /// Trust and startup session work completed: prompts may be sent.
    StartupReady,
    StartupFailed(String, StartupFailure),
    /// `--strict-config` caught late post-`app/ready` warnings or plugin startup errors: exit 2.
    StartupStrictError(String),
    /// What blocked startup was fixed (a session was started or loaded, or a reload succeeded):
    /// the block lifts (nothing is sent on its own).
    StartupRecovered,
    /// Selection clipboard copy completed on a blocking worker thread.
    CopyResult {
        chars: usize,
        bytes: usize,
        result: std::result::Result<mare_binding::clipboard::Method, String>,
    },
    /// Clipboard image/text read completed on a blocking worker thread.
    ClipboardPasteReady {
        /// start order of the clipboard read, so results are delivered in paste order
        sequence: u64,
        target: PasteTarget,
        report_error: bool,
        result: std::result::Result<Option<ClipboardPaste>, String>,
    },
    /// Settled outcome of a slash command submitted from the TUI (`sent_gen` tracks UI feedback).
    CommandOutcome(u64, serde_json::Value),
    /// The terminal behind a detachable session was replaced or went away.
    Terminal(crate::detach::TerminalEvent),
    /// Updates from the TUI's view-only browser listener (`/web`).
    Web(web::WebMsg),
}

/// Why startup was blocked, which decides what lifts the block: a `-c` / `--resume` that found
/// no session lifts with a new or loaded session (`/new`, `/resume`), a failed trust / project
/// configuration with a successful `/reload`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct TasksDockClipState {
    pub(in crate::app) budget: Option<usize>,
    pub(in crate::app) last_kept: usize,
    pub(in crate::app) width: usize,
    pub(in crate::app) height: usize,
    pub(in crate::app) layout_mh: Option<usize>,
    pub(in crate::app) below_hidden: bool,
    pub(in crate::app) other_submitted: usize,
    pub(in crate::app) other_priority_sig: u64,
    pub(in crate::app) chrome_rows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum KeyFocus {
    Editor,
    Blocks,
    Transcript,
    Select,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFailure {
    Trust,
    Resume,
}

pub(in crate::app) struct Widget {
    pub(super) node: Node,
    pub(super) has_anim: bool,
}

pub(in crate::app) struct StatusSegment {
    pub(super) node: Node,
    pub(super) keep: bool,
    pub(super) has_anim: bool,
}

pub(in crate::app) struct KeyReopenSelect {
    pub(super) items: Vec<SelectItem>,
    pub(super) selected: usize,
    pub(super) tab: usize,
    pub(super) filter: String,
}

struct App {
    /// commits held for `ui/commit-before`
    held: std::collections::VecDeque<HeldCommit>,
    held_seq: u64,
    host: Arc<Host>,
    ui: Arc<UiShared>,
    blocks: Vec<Block>,
    committed: usize,
    widgets: BTreeMap<(String, i64, String), Widget>,
    status: BTreeMap<(String, i64, u64, String), StatusSegment>,
    status_seq: u64,
    status_known_seq: std::collections::HashMap<String, u64>,
    working: Option<(String, Option<String>, Instant, bool)>,
    /// notification cards, auto-dismissed
    notices: Notices,
    editor: SharedEditor,
    last_editor_revision: u64,
    /// the startup gate (ready / blocked / recovered, the command-line prompt)
    startup: StartupGate,
    hint: Option<String>,
    modal: Option<Modal>,
    /// modals under the current one (`?` help opened from a list returns to it)
    modal_stack: Vec<Modal>,
    /// Approval modal temporarily hidden while inspecting the transcript (`<C-t>`),
    /// restored with its reply channel, selection, and scroll state on transcript close.
    suspended_approval: Option<Box<Modal>>,
    /// Prior searchable `Modal::Select` closed via a custom action key (e.g. Ctrl+X / Ctrl+D),
    /// preserved across confirmation dialogs so reopening retains item identity or visible position.
    last_key_select: Option<KeyReopenSelect>,
    /// True after an approval modal discards unbound printable input (e.g. typing `/help`), so
    /// a following `Enter` cannot accidentally approve/deny the pending tool call.
    approval_unhandled_input: bool,
    /// Last time the user typed, edited, submitted, or pasted into the main editor.
    last_editor_activity: Option<Instant>,
    /// True between emitting `input/queue-edit` and receiving the initial editor load from
    /// `ui/queue_edit.lua`, so that load is not treated as an external replacement and a rapid
    /// second Enter on the still-empty buffer cannot delete the queued message.
    queue_edit_loading: bool,
    /// Approval modals waiting for typing to go idle or an active modal to close.
    delayed_approvals: std::collections::VecDeque<Modal>,
    /// which-key: a prefix key of multi-key bindings was pressed (`ctrl+x` of `ctrl+x g`)
    pending_prefix: Option<(String, KeyFocus)>,
    completion: CompletionState,
    keymap: Keymap,
    history: PromptHistory,
    /// `--no-session` (`HostOptions.args.no_session`, set by `run` / the testkit): prompts are
    /// never written to `history.jsonl`
    no_session: bool,
    renderer: Renderer,
    frame: usize,
    width: usize,
    height: usize,
    quit_armed: Option<Instant>,
    /// Esc / Ctrl+C interrupted running work: until it has stopped (the working line is gone and
    /// no process tree is still being stopped) another Ctrl+C forces the stop
    interrupted: Option<Instant>,
    /// inside tmux
    in_tmux: bool,
    quit: bool,
    /// set by `ui.exit_guard(true)` (the jobs plugin while background jobs run): a user's exit
    /// asks through `app/exit-requested` instead of quitting
    exit_guard: bool,
    /// Ctrl+O: compact vs expanded tool output / thinking for everything still on screen
    expand_all: bool,
    /// `/show-reasoning`: render reasoning blocks expanded for this TUI instance
    show_reasoning: bool,
    /// Ctrl+Z: the loop hands the terminal back and stops the process (SIGTSTP)
    suspend_requested: bool,
    /// Ctrl+G: the loop pauses tty input, hands off the terminal, and spawns the external editor
    external_editor_requested: bool,
    /// Active async external editor child (`Ctrl+G`), if one is currently running
    external_editor: Option<input::external_editor::ExternalEditorSession>,
    /// Deferred screen clear requested while the terminal was handed off to another program
    deferred_clear: bool,
    /// Number of `UiCmd::Clear` commands processed by the app.
    clear_count: usize,
    /// Number of `App::dispatch` (`Host::submit_draft`) tasks currently in flight.
    dispatch_in_flight: std::rc::Rc<std::cell::Cell<usize>>,
    /// Monotonic counter bumped when a UI command renders visible feedback (notice, block, modal, print).
    ui_feedback_gen: u64,
    /// Monotonic generation bumped whenever the active modal changes (open, replace, close, pop).
    modal_generation: u64,
    /// Monotonic generation bumped whenever the main editor draft resets (submit, steer/follow-up,
    /// clear, replace), including full replacements through the synchronous editor bridge.
    draft_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Per-target paste order: each still-valid editor/modal target has its own start/delivery
    /// sequence so an invalidated target cannot block a new one.
    paste_queues: std::collections::HashMap<PasteTarget, PasteQueue>,
    /// Clipboard reader used by both paste entries (overridable in tests).
    clipboard_reader: ClipboardReader,
    /// Deferred OSC 2 window title requested while the terminal was handed off
    deferred_title: Option<String>,
    /// In-flight in-band Cursor Position Report (`CSI 6n`) used to re-anchor `renderer.top`
    cpr_pending: bool,
    /// Invalidated in-flight `CSI 6n` queries whose stale terminal replies have not arrived yet
    cpr_stale_replies: u8,
    /// `renderer.cursor_row()` when the in-flight CPR query was emitted
    cpr_cursor_row: usize,
    /// `renderer.position_epoch()` when the in-flight CPR query was emitted
    cpr_position_epoch: u64,
    /// the Ctrl+T transcript overlay
    transcript: TranscriptView,
    /// fullscreen alternate-screen mode with pinned bottom composer (`None` = inline scrollback)
    fullscreen: Option<FullscreenState>,
    editor_prompt: String,
    editor_placeholder: Option<String>,
    /// transient idle placeholder (`editor_config{ suggestion }`), over `editor_placeholder`
    editor_suggestion: Option<String>,
    editor_busy_placeholder: Option<String>,
    /// shell mode's look; set by the plugin that owns it, `None` = no shell mode
    shell_style: Option<mare_shared::ui::ShellStyle>,
    editor_border: Option<String>,
    /// image attachments for the next message: (editor element id, label, image block)
    attachments: Vec<(u64, String, serde_json::Value)>,
    image_counter: usize,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    /// key-conflict table
    conflict_table: Vec<mare_tui::keyconflict::Entry>,
    /// pastes without bracketed-paste markers / the stray Enter after one
    burst: mare_tui::paste::PasteBurst,
    /// burst detection only where pastes may arrive unbracketed: on by default on Windows, whose
    /// legacy console has no bracketed paste
    burst_enabled: bool,
    paste_guard: mare_tui::paste::PasteGuard,
    /// resize reflow: debounce state, per-terminal row cap
    reflow: mare_tui::reflow::ReflowState,
    reflow_cap: usize,
    /// how long the oldest finished block has waited for its pictures
    image_hold: mare_tui::image_hold::Hold,
    /// cells kept free at the end of each row under tmux / screen: the layout width is the
    /// terminal width minus this
    margin: usize,
    theme_cache: std::cell::RefCell<Option<(u64, Arc<Theme>)>>,
    /// `mare.o.reduce_motion`: spinners draw a static marker, frames don't animate
    reduce_motion: bool,
    /// True when the active streaming assistant block still has queued stable rows to drain.
    stream_commit_pending: bool,
    component_caches: Box<view::lua_components::ComponentCaches>,
    /// select mode: mouse selection in the live area, copied on release
    select: SelectMode,
    /// validated stacked region layout (`ui.layout`)
    layout: mare_shared::layout::LayoutConfig,
    /// Post-clip row budget published to `tasks` dock so Lua reachability mirrors rendered rows.
    tasks_dock_clip: Option<TasksDockClipState>,
    /// cumulative terminal capability replies (startup probe + late in-band replies;
    /// `probe_state.theme_dark` tracks authoritative DEC 2031 polarity when a mux owns it)
    probe_state: mare_tui::term_input::Probe,
    /// OS accessibility probe result merged into `ui.caps()` before `terminal_caps` overrides
    a11y: mare_binding::platform::A11yPrefs,
    /// whether `publish_caps` has published the initial capability table
    caps_published: bool,
    /// latest valid TTY pixel-derived cell size (`TIOCGWINSZ` / `WindowResized`)
    tty_cell_px: Option<(u32, u32)>,
    /// latest valid `CSI 16t` cell pixel size reply
    probed_cell_px: Option<(u32, u32)>,
    /// whether the terminal has answered our probe fence (DA1) at least once
    probe_complete: bool,
    /// whether we already triggered a one-shot in-band re-probe after a startup timeout
    late_reprobed: bool,
    /// Coalesced follow-up OSC 11 query deadline after DEC 2031 theme-change notifications.
    theme_osc11_due: Option<Instant>,
    /// Periodic Windows Terminal / console appearance poll deadline (when DEC 2031 is absent).
    win_appearance_due: Option<Instant>,
    /// Last Windows console background RGB read via `winprobe::console_background`.
    last_win_console_bg: Option<[u8; 3]>,
    /// Post-`app/ready` `--strict-config` failure message (triggers clean exit code 2).
    startup_strict_error: Option<String>,
    /// Serialized `ui/caps` waterfall state (latest sequence, in-flight flag, coalesced pending update).
    caps_queue: term::caps::CapsQueue,
    /// a detachable session without a terminal: nothing is drawn
    detached: bool,
    /// another terminal was attached while a program had it; drawn once that program is done
    attach_pending: bool,
    /// Optional view-only browser listener (`--web`, `webserver.enabled`, `/web`).
    web: web::TuiWebState,
}

impl App {
    pub(in crate::app) fn ed(&self) -> std::sync::MutexGuard<'_, Editor> {
        self.editor.lock()
    }

    pub(in crate::app) fn sync_editor_state(&mut self) {
        self.editor.sync_attachments(&self.attachments);
        let Some(synced) = self.editor.sync_state(&self.ui.editor_snapshot, self.last_editor_revision) else {
            let shell_level = self.ed().shell_level();
            self.completion.set_shell_level(shell_level);
            return;
        };
        self.completion.set_shell_level(synced.shell_level);
        if let Some(live) = synced.live_elements {
            self.attachments.retain(|(id, _, _)| live.contains(id));
            self.editor.sync_attachments(&self.attachments);
            if synced.lua_text_changed {
                self.prune_paste_queues();
                self.history.reset();
                self.request_completion(false);
                if self.queue_edit_loading {
                    self.queue_edit_loading = false;
                } else if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING
                {
                    self.cancel_queue_mode(true);
                }
            }
        }
        if synced.revision != self.last_editor_revision {
            self.last_editor_revision = synced.revision;
            if self.ui.has_shell_viewers() {
                let cursor = mare_shared::ui::cursor_byte_offset(&synced.text, synced.cursor);
                let image_markers = self
                    .ui
                    .editor_bridge_snapshot()
                    .map(|snap| snap.image_markers.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                self.ui.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::EditorState {
                    text: synced.text.to_string(),
                    cursor,
                    shell_mode: synced.shell_level > 0,
                    image_markers,
                });
            }
            if self.host.kernel.listener_count("editor/changed") > 0 {
                let sel = synced.selection.map(|((sr, sc), (er, ec))| {
                    let (ar, ac) = synced.anchor.unwrap_or((sr, sc));
                    let (hr, hc) = synced.head.unwrap_or((er, ec));
                    serde_json::json!({
                        "start": { "row": sr, "col": sc },
                        "end": { "row": er, "col": ec },
                        "anchor": { "row": ar, "col": ac },
                        "head": { "row": hr, "col": hc },
                        "text": synced.selected_text,
                    })
                });
                self.emit(
                    "editor/changed",
                    serde_json::json!({
                        "text": synced.text.as_str(),
                        "cursor": { "row": synced.cursor.0, "col": synced.cursor.1 },
                        "selection": sel,
                        "revision": synced.revision,
                    }),
                );
            }
        }
    }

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
        // fullscreen owns every row, so no terminal soft-wrap shows a cut code line's tail
        t.md.wrap_code = self.fullscreen.is_some();
        if self.renderer.color == ColorMode::NoColor {
            // NO_COLOR: a selected row is reverse video, not a background
            let sel = t.style("MareSelection");
            t.set_style("MareSelection", sel.bold().reverse());
        }
        let t = Arc::new(t);
        *self.theme_cache.borrow_mut() = Some((generation, t.clone()));
        t
    }

    /// The animation frame to draw ([`STATIC_FRAME`] under `reduce_motion`, otherwise
    /// [`mare_tui::render::WALL_CLOCK_FRAME`] so `Node::Spinner` advances by wall clock).
    fn anim_frame(&self) -> usize {
        if self.reduce_motion { STATIC_FRAME } else { mare_tui::render::WALL_CLOCK_FRAME }
    }

    // --------------------------------------------------------------
    // input
    // --------------------------------------------------------------
    fn emit(&self, event: &'static str, payload: serde_json::Value) {
        let h = self.host.clone();
        tokio::task::spawn_local(async move { h.emit_json(event, payload).await });
    }

    fn push_notice(&mut self, notice: (String, String, Instant)) {
        self.push_notice_with_id(notice, None);
    }

    fn push_notice_with_id(&mut self, notice: (String, String, Instant), id: Option<String>) {
        self.ui.record_notification(&notice.0, &notice.1);
        self.notices.push_with_id(notice, id);
    }

    fn push_notice_for_id(&mut self, text: &str, level: &str, life: Duration, id: &str) {
        self.notices.push_for_with_id(text, level, life, id);
        self.ui.record_notification(text, level);
    }

    pub(in crate::app) fn disarm_quit(&mut self) {
        self.quit_armed = None;
        self.notices.remove_by_id(QUIT_NOTICE_ID);
    }

    pub(in crate::app) fn reset_after_editor_replace(&mut self) {
        self.sync_editor_state();
        self.history.reset();
        self.request_completion(false);
    }

    pub(in crate::app) fn sync_position_known(&self) {
        let known = self.renderer.scroll_insert_ready();
        let mut caps = self.ui.caps.write().unwrap();
        if let Some(obj) = caps.as_object_mut() {
            obj.insert("position_known".into(), serde_json::Value::Bool(known));
        }
    }

    pub(in crate::app) fn invalidate_cpr(&mut self) {
        if std::mem::take(&mut self.cpr_pending) {
            self.cpr_stale_replies = self.cpr_stale_replies.saturating_add(1);
        }
    }

    pub(in crate::app) fn maybe_request_cpr(&mut self) {
        if self.renderer.caps.scroll_region
            && self.renderer.top().is_none()
            && !self.cpr_pending
            && self.cpr_stale_replies == 0
        {
            self.cpr_pending = true;
            self.cpr_cursor_row = self.renderer.cursor_row();
            self.cpr_position_epoch = self.renderer.position_epoch();
            mare_tui::out::write_own(b"\x1b[6n".to_vec());
        }
    }

    pub(in crate::app) fn handle_cpr_reply(&mut self, row: usize) {
        if self.cpr_stale_replies > 0 {
            self.cpr_stale_replies -= 1;
            if self.cpr_stale_replies == 0 && !self.transcript.is_open() {
                self.maybe_request_cpr();
            }
            return;
        }
        let was_pending = self.cpr_pending;
        self.cpr_pending = false;
        if was_pending
            && self.renderer.top().is_none()
            && self.renderer.cursor_row() == self.cpr_cursor_row
            && self.renderer.position_epoch() == self.cpr_position_epoch
        {
            self.probe_state.cursor_row = Some(row);
            self.renderer.anchor(row);
            self.sync_position_known();
        } else if was_pending && !self.transcript.is_open() {
            // The reply belonged to an earlier frame whose live-area row may have shifted; re-query.
            self.maybe_request_cpr();
        }
    }

    /// Update the shared terminal cell pixel dimensions across `probe_state`, published `ui.caps`,
    /// and the image renderer so resize, handoff reacquire, and in-band probes share one source of truth.
    pub(in crate::app) fn update_cell_px(&mut self, cw: u32, ch: u32, now: Instant) -> bool {
        if cw == 0 || ch == 0 {
            return false;
        }
        self.tty_cell_px = Some((cw, ch));
        self.probed_cell_px = None;
        self.probe_state.cell_px = Some((cw, ch));
        if let Some(obj) = self.ui.caps.write().unwrap().as_object_mut() {
            obj.insert("cell_px".into(), serde_json::json!([cw, ch]));
        }
        let before = mare_tui::image::generation();
        mare_tui::image::set_cell_px(cw, ch);
        let changed = mare_tui::image::generation() != before;
        if changed {
            self.transcript.invalidate_cache();
            self.reflow.invalidated(now);
        }
        changed
    }

    pub(in crate::app) fn requeue_dropped_replay(
        &mut self,
        dropped: Option<mare_tui::reflow::RebuildTrigger>,
        now: Instant,
    ) {
        if let Some(trigger) = dropped {
            self.reflow.requeue(trigger, now);
        }
    }

    pub(in crate::app) fn erase_live_area(&mut self, now: Instant) {
        let dropped = self.renderer.erase();
        self.requeue_dropped_replay(dropped, now);
    }

    pub(in crate::app) fn invalidate_live_area(&mut self, now: Instant) {
        let dropped = self.renderer.invalidate();
        self.requeue_dropped_replay(dropped, now);
    }

    /// Single entry point for terminal dimension updates (resize event, post-handoff sync).
    pub(in crate::app) fn apply_terminal_size(&mut self, cols: u16, rows: u16, now: Instant) {
        let lw = self.layout_width(cols);
        self.width = lw as usize;
        self.height = rows as usize;
        self.ui.width.store(lw, std::sync::atomic::Ordering::Relaxed);
        self.ui.height.store(rows, std::sync::atomic::Ordering::Relaxed);
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.on_resize();
            self.renderer.width = cols as usize;
            self.renderer.height = (rows as usize).max(1);
            if self.select.active() {
                self.leave_select_mode();
            }
        } else if self.transcript.is_open() {
            self.renderer.width = cols as usize;
            self.renderer.height = (rows as usize).max(1);
            self.invalidate_live_area(now);
        } else {
            let dropped = self.renderer.stage_resize(cols as usize, rows as usize);
            self.requeue_dropped_replay(dropped, now);
        }
        self.invalidate_cpr();
        self.sync_position_known();
        if self.fullscreen.is_none() {
            self.reflow.resized(lw as usize, now);
        }
        self.emit("ui/resize", serde_json::json!({ "width": lw, "height": rows }));
    }

    /// Unified post-handoff terminal reacquisition (`SIGCONT` and external editor return).
    pub(in crate::app) fn reacquire_terminal(&mut self, now: Instant) {
        self.reacquire_terminal_with_size(tty::window_size().ok(), now);
    }

    pub(in crate::app) fn reacquire_terminal_with_size(&mut self, ws: Option<tty::WindowSize>, now: Instant) {
        self.ui.focus_known.store(false, std::sync::atomic::Ordering::Relaxed);
        self.invalidate_live_area(now);
        self.cpr_pending = false;
        self.cpr_stale_replies = 0;
        self.sync_position_known();
        if let Some(ws) = ws {
            let (w, h) = (ws.cols, ws.rows);
            let lw = self.layout_width(w);
            if lw as usize != self.width
                || h as usize != self.height
                || w as usize != self.renderer.width
                || h as usize != self.renderer.height
            {
                self.apply_terminal_size(w, h, now);
            }
            if let (Some(pw), Some(ph)) = (ws.pixel_width, ws.pixel_height)
                && w > 0
                && h > 0
            {
                let (cw, ch) = mare_tui::image::cell_size_from_terminal_pixels(pw, ph, w, h);
                self.update_cell_px(cw, ch, now);
            }
        }
        if std::mem::take(&mut self.deferred_clear) && !self.transcript.is_open() {
            if let Some(fs) = self.fullscreen.as_mut() {
                fs.clear();
            } else {
                self.renderer.clear_screen();
            }
        }
        if let Some(title) = self.deferred_title.take() {
            mare_tui::out::title(&title);
        }
        if self.transcript.is_open() {
            self.transcript.frame.clear();
        } else if let Some(fs) = self.fullscreen.as_mut() {
            fs.invalidate_frame();
        }
    }

    /// A user asked to leave (quit keys, `/exit`): with an exit guard set, its owner decides
    /// (`app/exit-requested` → `ui.exit{force=true}` once confirmed); signals and a closed
    /// terminal never ask.
    fn request_quit(&mut self) {
        if self.exit_guard {
            self.emit("app/exit-requested", serde_json::json!({}));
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
        // double-Esc opens the /undo picker only with an empty input
        self.emit("key/interrupt", serde_json::json!({ "editor_empty": self.ed().is_empty() }));
    }

    /// The interrupted work hasn't stopped yet: its working line is still
    /// up, or a process tree is still being stopped.
    fn stopping(&self) -> bool {
        self.interrupted.is_some() && (self.working.is_some() || mare_binding::stopping::active())
    }

    pub(in crate::app) fn bump_ui_feedback(&mut self) {
        self.ui_feedback_gen = self.ui_feedback_gen.wrapping_add(1);
    }

    pub(in crate::app) fn handle_command_outcome(&mut self, sent_gen: u64, outcome: serde_json::Value) {
        if self.ui_feedback_gen == sent_gen
            && outcome.get("ok").and_then(|v| v.as_bool()) == Some(true)
            && let Some(msg) = outcome.get("message").and_then(|v| v.as_str()).map(str::trim)
            && !msg.is_empty()
        {
            self.push_notice((msg.to_string(), "info".to_string(), app_now()));
        }
    }

    fn dispatch(&mut self, text: String, images: Vec<serde_json::Value>, image_markers: Vec<serde_json::Value>) {
        struct InFlightGuard(std::rc::Rc<std::cell::Cell<usize>>);
        impl Drop for InFlightGuard {
            fn drop(&mut self) {
                self.0.set(self.0.get().saturating_sub(1));
            }
        }
        let h = self.host.clone();
        self.dispatch_in_flight.set(self.dispatch_in_flight.get() + 1);
        let guard = InFlightGuard(self.dispatch_in_flight.clone());
        let is_slash_cmd = text.trim_start().starts_with('/') && images.is_empty() && image_markers.is_empty();
        if is_slash_cmd {
            let tx = self.app_tx.clone();
            let sent_gen = self.ui_feedback_gen;
            tokio::task::spawn_local(async move {
                let _guard = guard;
                let outcome = h.submit_command(&text).await;
                let _ = tx.send(AppMsg::CommandOutcome(sent_gen, outcome));
            });
        } else {
            tokio::task::spawn_local(async move {
                let _guard = guard;
                h.submit_draft(&text, images, image_markers).await;
            });
        }
    }

    /// The width layout uses for a terminal `w` cells wide (the tmux / screen margin taken off).
    fn layout_width(&self, w: u16) -> u16 {
        w.saturating_sub(self.margin as u16).max(1)
    }

    pub(in crate::app) fn is_approval_modal(&self) -> bool {
        matches!(self.modal, Some(Modal::Select { approval: true, .. }))
    }

    pub(in crate::app) fn prompt_delay_remaining(&self, now: Instant) -> Option<Duration> {
        self.last_editor_activity.and_then(|last| {
            last.checked_add(PROMPT_TYPING_IDLE_DELAY)
                .and_then(|show_at| show_at.checked_duration_since(now))
                .filter(|delay| !delay.is_zero())
        })
    }

    pub(in crate::app) fn record_editor_activity(&mut self, now: Instant) {
        self.last_editor_activity = Some(now);
    }

    pub(in crate::app) fn delayed_prompt_deadline(&self, now: Instant) -> Option<Instant> {
        if self.delayed_approvals.is_empty() || self.modal.is_some() || self.suspended_approval.is_some() {
            return None;
        }
        let needs_idle_delay = matches!(self.delayed_approvals.front(), Some(Modal::Select { approval: true, .. }));
        Some(match needs_idle_delay.then(|| self.prompt_delay_remaining(now)).flatten() {
            Some(delay) => now + delay,
            None => now,
        })
    }

    pub(in crate::app) fn set_modal(&mut self, modal: Option<Modal>) {
        if let Some(Modal::Info { title: old_title, .. }) = &self.modal
            && !matches!(&modal, Some(Modal::Info { title, .. }) if title == old_title)
            && self.ui.has_shell_mirror()
        {
            self.ui.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::OverlayClosed { title: old_title.clone() });
        }
        self.modal = modal;
        self.approval_unhandled_input = false;
        if self.modal.is_some() {
            self.blur_tasks_dock();
            self.leave_block_focus();
        }
        self.modal_generation += 1;
        self.prune_paste_queues();
    }

    pub(in crate::app) fn take_modal(&mut self) -> Option<Modal> {
        let prev = self.modal.take();
        if let Some(Modal::Info { title, .. }) = &prev
            && self.ui.has_shell_mirror()
        {
            self.ui.emit_shell_mirror(mare_shared::ui::ShellMirrorEvent::OverlayClosed { title: title.clone() });
        }
        if prev.is_some() {
            self.approval_unhandled_input = false;
            self.modal_generation += 1;
            self.prune_paste_queues();
        }
        prev
    }

    pub(in crate::app) fn bump_draft_generation(&mut self) {
        self.draft_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.prune_paste_queues();
    }

    pub(in crate::app) fn activate_select_modal(&mut self, modal: Modal) {
        self.disarm_quit();
        if self.select.active() {
            self.leave_select_mode();
        }
        self.push_overlay_under_modal();
        self.reset_select_row_failures();
        self.set_modal(Some(modal));
        self.notify_highlight();
    }

    pub(in crate::app) fn maybe_show_delayed_prompts(&mut self, now: Instant) -> bool {
        if self.delayed_approvals.is_empty() || self.modal.is_some() || self.suspended_approval.is_some() {
            return false;
        }
        let needs_idle_delay = matches!(self.delayed_approvals.front(), Some(Modal::Select { approval: true, .. }));
        if needs_idle_delay && self.prompt_delay_remaining(now).is_some() {
            return false;
        }
        let Some(modal) = self.delayed_approvals.pop_front() else {
            return false;
        };
        self.activate_select_modal(modal);
        true
    }

    /// Suspend an active approval modal and open (or uncover) the transcript overlay so the user
    /// can inspect conversation context without dropping or answering the pending approval.
    pub(in crate::app) fn inspect_transcript_from_approval(&mut self) {
        if !self.is_approval_modal() {
            return;
        }
        if let Some(modal) = self.take_modal()
            && let Some(prev) = self.suspended_approval.replace(Box::new(modal))
        {
            self.modal_stack.push(*prev);
        }
        if self.transcript.is_open() && !self.transcript.is_plugin_view() {
            self.pending_prefix = None;
            self.transcript.frame.clear();
        } else {
            if self.transcript.is_plugin_view() {
                self.save_current_view_scroll();
                self.transcript.clear_plugin_view();
                *self.ui.transcript_title.write().unwrap() = None;
                *self.ui.transcript_view_id.write().unwrap() = None;
            }
            self.transcript_overlay();
        }
    }

    pub(in crate::app) fn mark_modal_drawn(&mut self) {
        if !self.modal_visible_in_current_view() {
            return;
        }
        if let Some(Modal::Select { drawn, .. }) = self.modal.as_mut() {
            *drawn = true;
        }
    }

    /// Whether the active modal should draw and receive input in the current view.
    /// Child-originated approval dialogs only show in the parent main view or in the matching
    /// child's `ui.transcript` view; when viewing another child or the parent transcript, they stay
    /// hidden and non-interactive without cancelling.
    pub(in crate::app) fn modal_visible_in_current_view(&self) -> bool {
        let Some(modal) = &self.modal else {
            return false;
        };
        let Some(owner) = modal.approval_subagent_id() else {
            return true;
        };
        if !self.transcript.is_open() {
            return true;
        }
        self.transcript.subagent_id.as_deref() == Some(owner)
    }

    pub(in crate::app) fn pop_modal_or_promote_delayed(&mut self) {
        self.set_modal(None);
        if let Some(mut popped) = self.modal_stack.pop() {
            if let Modal::Select { approval: true, drawn, .. } = &mut popped {
                *drawn = false;
                if self.prompt_delay_remaining(app_now()).is_some() {
                    self.delayed_approvals.push_front(popped);
                    return;
                }
            }
            self.set_modal(Some(popped));
            self.notify_highlight();
        } else {
            self.maybe_show_delayed_prompts(app_now());
        }
    }

    /// Exit queue selection or editing mode and notify Lua (`input/queue-cancel`).
    /// Returns the previous queue mode.
    pub(in crate::app) fn cancel_queue_mode(&mut self, keep_editor: bool) -> u8 {
        self.queue_edit_loading = false;
        let mode = self.ui.queue_mode.swap(mare_tui::queue_keys::OFF, std::sync::atomic::Ordering::Relaxed);
        if mode != mare_tui::queue_keys::OFF {
            self.emit("input/queue-cancel", serde_json::json!({ "keep_editor": keep_editor }));
        }
        mode
    }

    /// Replace the editor text from a non-typing source (e.g. Ctrl+R history search),
    /// cancelling any active queue-message edit so submitting will not overwrite the queue.
    pub(in crate::app) fn apply_set_editor(&mut self, text: String) {
        if let Some(session) = self.external_editor.as_mut() {
            session.pending_editor_cmds.push(UiCmd::SetEditor {
                text,
                images: Vec::new(),
                image_markers: Vec::new(),
                keep_draft: false,
                prepend: false,
            });
            return;
        }
        if self.ui.queue_mode.load(std::sync::atomic::Ordering::Relaxed) == mare_tui::queue_keys::EDITING {
            self.cancel_queue_mode(true);
        }
        self.bump_draft_generation();
        self.ed().set_text(&text);
        self.reset_after_editor_replace();
    }
}

pub(in crate::app) const QUIT_NOTICE_ID: &str = "quit-confirm";

/// Monotonic timestamp aligned with tokio's clock when running under a runtime (enabling paused-time tests).
pub(in crate::app) fn app_now() -> Instant {
    if tokio::runtime::Handle::try_current().is_ok() { tokio::time::Instant::now().into_std() } else { Instant::now() }
}

impl Drop for App {
    fn drop(&mut self) {
        self.ui.clear_editor_bridge();
    }
}
