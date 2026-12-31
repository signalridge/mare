//! `App::new`.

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
        let layout = ui.layout.read().unwrap().clone();
        let editor = SharedEditor::default();
        let draft_generation = editor.draft_generation_handle();
        ui.install_editor_bridge(Arc::new(editor.clone()));
        let term_color = host.kernel.config().pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
        let alt_screen_mode = host
            .kernel
            .config()
            .pointer("/terminal/alternate_screen")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string();
        let fullscreen = mare_tui::termcaps::resolve_alt_screen(&alt_screen_mode, &mare_shared::term_env::var)
            .then(FullscreenState::new);
        let mut renderer = Renderer::new(w as usize);
        renderer.color =
            mare_shared::style::ColorMode::resolve(term_color.as_deref(), &mare_shared::term_env::var, None);
        if ui.theme.read().unwrap().color_mode != renderer.color {
            ui.theme.write().unwrap().color_mode = renderer.color;
            mare_shared::style::theme_changed();
        }
        let mut app = Self {
            host,
            ui,
            blocks: vec![],
            committed: 0,
            widgets: BTreeMap::new(),
            status: BTreeMap::new(),
            status_seq: 0,
            status_known_seq: std::collections::HashMap::new(),
            working: None,
            // Windows: one-time hint about the console host / Windows Terminal keys
            notices: Notices::new(startup_hint.clone()),
            editor,
            last_editor_revision: 0,
            startup: StartupGate::new(),
            hint: None,
            modal: None,
            modal_stack: vec![],
            suspended_approval: None,
            last_key_select: None,
            approval_unhandled_input: false,
            last_editor_activity: None,
            queue_edit_loading: false,
            delayed_approvals: Default::default(),
            pending_prefix: None,
            completion: CompletionState::default(),
            keymap,
            history: PromptHistory::load(),
            no_session: false,
            renderer,
            frame: 0,
            width: w as usize,
            height: h as usize,
            quit_armed: None,
            interrupted: None,
            in_tmux: mare_shared::ansi::is_tmux_env(mare_shared::term_env::var),
            quit: false,
            exit_guard: false,
            suspend_requested: false,
            external_editor_requested: false,
            expand_all: false,
            show_reasoning: false,
            external_editor: None,
            deferred_clear: false,
            clear_count: 0,
            dispatch_in_flight: Default::default(),
            ui_feedback_gen: 0,
            modal_generation: 0,
            draft_generation,
            paste_queues: std::collections::HashMap::new(),
            clipboard_reader: std::sync::Arc::new(read_clipboard),
            deferred_title: None,
            cpr_pending: false,
            cpr_stale_replies: 0,
            cpr_cursor_row: 0,
            cpr_position_epoch: 0,
            transcript: TranscriptView::default(),
            fullscreen,
            editor_prompt: "❯ ".into(),
            editor_placeholder: None,
            editor_suggestion: None,
            editor_busy_placeholder: None,
            shell_style: None,
            editor_border: None,
            attachments: vec![],
            image_counter: 0,
            app_tx,
            reflow: Default::default(),
            burst: Default::default(),
            burst_enabled: cfg!(windows),
            conflict_table: mare_tui::keyconflict::builtin(),
            paste_guard: mare_tui::paste::PasteGuard::for_env(&mare_shared::term_env::var),
            reflow_cap: mare_tui::reflow::max_rows(&mare_shared::term_env::var),
            held: Default::default(),
            held_seq: 0,
            image_hold: Default::default(),
            margin: 0,
            theme_cache: Default::default(),
            reduce_motion: false,
            stream_commit_pending: false,
            component_caches: Default::default(),
            select: SelectMode::new(),
            layout,
            tasks_dock_clip: None,
            probe_state: Default::default(),
            a11y: Default::default(),
            caps_published: false,
            tty_cell_px: None,
            probed_cell_px: None,
            probe_complete: false,
            late_reprobed: false,
            theme_osc11_due: None,
            win_appearance_due: None,
            last_win_console_bg: None,
            startup_strict_error: None,
            caps_queue: Default::default(),
            detached: false,
            attach_pending: false,
            web: web::TuiWebState::default(),
        };
        app.renderer.height = h as usize;
        if let Some(text) = startup_hint {
            app.ui.record_notification(&text, "warning");
        }
        if let Some(text) = crate::detach::take_notice() {
            app.push_notice((text, "warning".into(), Instant::now()));
        }
        let tx = app.app_tx.clone();
        crate::detach::watch(move |event| drop(tx.send(AppMsg::Terminal(event))));
        app
    }
}

pub(super) fn apply_host_config(app: &mut App, config: &serde_json::Value) {
    // width rules appended in init.lua (`char_widths`)
    if let Some(list) = config.get("char_widths").and_then(|v| v.as_array().cloned()) {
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
    mare_tui::keyconflict::append_config_entries(&mut app.conflict_table, config);
    app.burst_enabled = config.get("paste_burst").and_then(|v| v.as_bool()).unwrap_or(app.burst_enabled);
}
