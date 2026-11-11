//! `App::new`.

use super::input::prompt_history::load_history;
use super::*;

impl App {
    /// The app state for a `w`×`h` terminal (no terminal is touched: `run` and the e2e
    /// [`testkit`] both start here).
    pub(super) fn new(
        host: Arc<Host>,
        ui: Arc<UiShared>,
        app_tx: mpsc::UnboundedSender<AppMsg>,
        w: u16,
        h: u16,
    ) -> Self {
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
            tcursor: false,
            held: Default::default(),
            held_seq: 0,
            image_hold: Default::default(),
            margin: 0,
            theme_cache: Default::default(),
            reduce_motion: false,
            hints_cache: Default::default(),
            working_cache: Default::default(),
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
}
