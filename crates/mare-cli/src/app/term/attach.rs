//! Detachable sessions: the terminal behind the TUI goes away and another one takes its place
//! while the session keeps running (`crate::detach`).

use super::probe::{forget_probe, reprobe_inband_full};
use crate::app::*;
use crate::detach::TerminalEvent;

/// How long the last frame may take to reach the terminal before it is let go.
const LAST_FRAME_WAIT: Duration = Duration::from_secs(1);

impl App {
    pub(in crate::app) fn handle_terminal_event(&mut self, event: &TerminalEvent) {
        match event {
            TerminalEvent::Detached => {
                self.detached = true;
                self.ui.detach_attached.store(false, std::sync::atomic::Ordering::Release);
                self.attach_pending = false;
            }
            TerminalEvent::Attached => {
                self.detached = false;
                self.ui.detach_attached.store(true, std::sync::atomic::Ordering::Release);
                // before the check: an editor's return must not turn on what only the old
                // terminal knew
                mare_tui::modes::terminal_replaced();
                if mare_tui::modes::handed_off() {
                    self.attach_pending = true;
                } else {
                    mare_tui::modes::resume();
                    self.redraw_on_new_terminal();
                }
            }
        }
    }

    /// The program that had the terminal when another one was attached is done.
    pub(in crate::app) fn finish_pending_attach(&mut self) {
        if std::mem::take(&mut self.attach_pending) {
            self.redraw_on_new_terminal();
        }
    }

    /// Re-read every environment-derived terminal setting from [`mare_shared::term_env`].
    ///
    /// Runs before [`App::reacquire_terminal`] so a changed tmux/screen line-end margin produces
    /// the new layout width (and `ui/resize`) even when the terminal's column count did not change.
    pub(in crate::app) fn refresh_terminal_env(&mut self) {
        let env = mare_shared::term_env::var;
        self.in_tmux = mare_shared::ansi::is_tmux_env(env);
        self.paste_guard = mare_tui::paste::PasteGuard::for_env(&env);
        self.reflow_cap = mare_tui::reflow::max_rows(&env);
        self.margin = mare_tui::termcaps::line_end_margin(&env);
        mare_shared::style::set_bce(mare_tui::termcaps::supports_bce_ech(&env));
        let osc8 = super::caps::hyperlinks_by_env(&env);
        if self.ui.theme.read().unwrap().md.osc8 != osc8 {
            self.ui.theme.write().unwrap().md.osc8 = osc8;
            mare_shared::style::theme_changed();
        }
        let cfg = self.host.kernel.config();
        let img_gen_before = mare_tui::image::generation();
        mare_tui::image::set_protocol(super::caps::image_protocol(&cfg, &env, None));
        if mare_tui::image::generation() != img_gen_before {
            self.transcript.invalidate_cache();
        }
        let term_color = cfg.pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
        let color = mare_shared::style::ColorMode::resolve(term_color.as_deref(), &env, None);
        self.renderer.color = color;
        if self.ui.theme.read().unwrap().color_mode != color {
            self.ui.theme.write().unwrap().color_mode = color;
            mare_shared::style::theme_changed();
        }
    }

    /// Everything on the new terminal is drawn from scratch, and it is asked what it can do.
    fn redraw_on_new_terminal(&mut self) {
        let now = app_now();
        // set again below when the new terminal reports pixels
        self.tty_cell_px = None;
        self.refresh_terminal_env();
        self.reacquire_terminal(now);
        let lw = self.layout_width(self.renderer.width as u16);
        if lw as usize != self.width {
            self.width = lw as usize;
            self.ui.width.store(lw, std::sync::atomic::Ordering::Relaxed);
        }
        forget_probe(self);
        self.rebuild_history();
        self.emit("ui/resume", serde_json::json!({}));
        if reprobe_inband_full(self) {
            // the query also asks for the cursor position: a frame drawn before the answer must
            // not take it for its own
            self.cpr_pending = true;
            self.cpr_cursor_row = self.renderer.cursor_row();
            self.cpr_position_epoch = self.renderer.position_epoch();
        }
    }

    /// Release the terminal and keep running.
    pub(in crate::app) fn detach_terminal(&mut self) {
        if !self.transcript.is_open() && !self.is_fullscreen() {
            self.erase_live_area(app_now());
        }
        mare_tui::out::wait_idle(LAST_FRAME_WAIT);
        crate::detach::detach();
        self.detached = true;
        self.ui.detach_attached.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refresh_and_forget_redetect_all_terminal_capabilities_on_reattach() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let opts = HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_plugin::Mode::Tui,
                    config: serde_json::json!({ "plugins": { "onboarding": { "plugins": false } } }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({}),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(ui_tx);
                let host = Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 100, 30);
                let app = &mut app;

                // 1. kitty, truecolor, outside tmux.
                mare_shared::term_env::set(&env_map(&[
                    ("TERM_PROGRAM", "kitty"),
                    ("TERM", "xterm-kitty"),
                    ("COLORTERM", "truecolor"),
                    ("KITTY_WINDOW_ID", "1"),
                ]));
                app.refresh_terminal_env();
                forget_probe(app);
                assert!(!app.in_tmux);
                assert_eq!(app.margin, 0);
                assert_eq!(app.renderer.color, ColorMode::TrueColor);
                assert!(app.ui.theme.read().unwrap().md.osc8);
                assert_eq!(mare_tui::image::protocol(), mare_tui::image::Protocol::Kitty);
                let c = app.ui.caps.read().unwrap().clone();
                assert_eq!(c["color_depth"], "truecolor");
                assert_eq!(c["images"], "kitty");
                assert_eq!(c["hyperlinks"], true);
                assert_eq!(c["multiplexer"], "");
                let n = mare_tui::out::notify_bytes("mare", "hi", "auto", false);
                assert!(n.starts_with(b"\x1b]99;"), "kitty notify: {n:?}");

                // 2. xterm-256color without COLORTERM/TERM_PROGRAM/KITTY_WINDOW_ID (absent = unset).
                mare_shared::term_env::set(&env_map(&[("TERM", "xterm-256color")]));
                app.refresh_terminal_env();
                forget_probe(app);
                assert!(!app.in_tmux);
                assert_eq!(app.margin, 0);
                assert_eq!(app.renderer.color, ColorMode::Ansi256);
                assert!(!app.ui.theme.read().unwrap().md.osc8);
                assert_eq!(mare_tui::image::protocol(), mare_tui::image::Protocol::None);
                let c = app.ui.caps.read().unwrap().clone();
                assert_eq!(c["color_depth"], "256");
                assert_eq!(c["truecolor"], false);
                assert_eq!(c["term_program"], "");
                assert_eq!(c["images"], "none");
                assert_eq!(c["hyperlinks"], false);
                assert_eq!(mare_tui::out::notify_bytes("mare", "hi", "auto", false), b"\x07");
                assert_eq!(mare_tui::out::notify_bytes("mare", "hi", "auto", true), b"\x07");

                // 3. TERM=dumb + NO_COLOR=1.
                mare_shared::term_env::set(&env_map(&[("TERM", "dumb"), ("NO_COLOR", "1")]));
                app.refresh_terminal_env();
                forget_probe(app);
                assert_eq!(app.renderer.color, ColorMode::NoColor);
                assert!(!app.ui.theme.read().unwrap().md.osc8);
                assert_eq!(mare_tui::image::protocol(), mare_tui::image::Protocol::None);
                let c = app.ui.caps.read().unwrap().clone();
                assert_eq!(c["color_depth"], "none");
                assert_eq!(c["no_color"], true);
                assert_eq!(mare_tui::out::notify_bytes("mare", "hi", "auto", false), b"\x07");

                // 4. Inside tmux (with outer kitty markers).
                mare_shared::term_env::set(&env_map(&[
                    ("TERM_PROGRAM", "kitty"),
                    ("TERM", "tmux-256color"),
                    ("KITTY_WINDOW_ID", "1"),
                    ("TMUX", "/tmp/tmux-1/default,1,0"),
                    ("TMUX_PANE", "%0"),
                ]));
                app.refresh_terminal_env();
                forget_probe(app);
                assert!(app.in_tmux);
                assert_eq!(app.margin, 1);
                assert_eq!(mare_tui::image::protocol(), mare_tui::image::Protocol::None);
                assert!(!app.ui.theme.read().unwrap().md.osc8);
                let c = app.ui.caps.read().unwrap().clone();
                assert_eq!(c["multiplexer"], "tmux");
                assert_eq!(c["images"], "none");
                assert_eq!(c["hyperlinks"], false);
                let n = mare_tui::out::notify_bytes("mare", "hi", "auto", false);
                assert!(n.starts_with(b"\x1bPtmux;\x1b\x1b]99;"), "tmux-wrapped kitty notify: {n:?}");
                assert!(mare_shared::ansi::passthrough("\x1b]52;c;QQ==\x07").starts_with("\x1bPtmux;"));

                // 5. Back outside tmux (Apple_Terminal): tmux markers are now unset.
                mare_shared::term_env::set(&env_map(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")]));
                app.refresh_terminal_env();
                forget_probe(app);
                assert!(!app.in_tmux);
                assert_eq!(app.margin, 0);
                assert_eq!(app.renderer.color, ColorMode::Ansi256);
                assert!(!app.ui.theme.read().unwrap().md.osc8);
                let c = app.ui.caps.read().unwrap().clone();
                assert_eq!(c["multiplexer"], "");
                assert_eq!(c["term_program"], "Apple_Terminal");
                assert_eq!(mare_tui::out::notify_bytes("mare", "hi", "auto", false), b"\x07");
                assert!(!mare_shared::ansi::passthrough("\x1b]52;c;QQ==\x07").starts_with("\x1bPtmux;"));
            })
            .await;
    }
}
