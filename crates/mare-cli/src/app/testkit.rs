use super::*;

pub struct Vt {
    app: App,
    ui: Arc<UiShared>,
    ui_rx: mpsc::UnboundedReceiver<UiCmd>,
    app_rx: mpsc::UnboundedReceiver<AppMsg>,
    pub host: Arc<Host>,
    started: bool,
    startup: Option<tokio::task::JoinHandle<()>>,
    taps: mare_kernel::EventCursor,
    turns_ended: usize,
    loop_state: Option<Box<super::event_loop::LoopState>>,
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
        let taps = host.kernel.open_cursor(Arc::new(|_| Some(true)));
        let (app_tx, app_rx) = mpsc::unbounded_channel();
        let mut app = App::new(host.clone(), ui.clone(), app_tx, w, h);
        app.renderer.anchor(0);
        // keys arrive here at machine speed but are typed keys, never a paste (pastes go
        // through `paste`): the unbracketed-paste heuristic (on by default on Windows) would
        // read every typed line + Enter as a pasted newline. Its timing has its own tests
        // (`mare_tui::paste`)
        app.burst_enabled = false;
        Ok(Self {
            app,
            ui,
            ui_rx,
            app_rx,
            host,
            started: false,
            startup: None,
            taps,
            turns_ended: 0,
            loop_state: None,
            _lock: lock,
        })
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
            self.startup = Some(tokio::task::spawn_local(async move {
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
                // as the TUI does (event_loop.rs)
                crate::app::startup::gate::finish_startup(&h).await;
            }));
            for _ in 0..4 {
                tokio::task::yield_now().await;
                self.drain();
            }
            self.drain();
            self.app.render();
        }
    }

    /// End the virtual app's producers and drain the Host before its files are released.
    pub async fn shutdown(&mut self) {
        if let Some(startup) = self.startup.take() {
            startup.abort();
            let _ = startup.await;
        }
        let _ = self.host.abort().await;
        self.host.shutdown().await;
    }

    /// How many agent runs have ended (`turn/completed`) so far.
    pub fn turns_ended(&mut self) -> usize {
        while let Ok(Some(rec)) = self.taps.try_recv() {
            if let mare_kernel::CursorRecord::Event { event, .. } = rec
                && event.name == "turn/completed"
            {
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
                AppMsg::SetEditor(text) => {
                    self.app.ed().set_text(&text);
                    self.app.sync_editor_state();
                }
                AppMsg::Caps(caps) => self.app.apply_caps(caps),
                AppMsg::CommitReady(id, lines) => self.app.commit_ready(id, lines),
                AppMsg::Completions(seq, items) => self.app.apply_completions(seq, items),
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
        self.app.startup.starting
    }

    /// The editor's current text.
    pub fn editor_text(&self) -> String {
        self.app.ed().raw_text().clone()
    }

    pub fn quit_requested(&self) -> bool {
        self.app.quit
    }

    pub fn busy(&self) -> bool {
        self.app.working.is_some()
    }

    /// Whether the app currently schedules timed animation redraws.
    pub fn animating(&self) -> bool {
        self.app.animating()
    }

    /// Current animation frame counter.
    pub fn anim_frame_count(&self) -> usize {
        self.app.frame
    }

    /// Initialize (or reset) the production `LoopState` bound to the current tokio clock.
    pub fn reset_loop_state(&mut self) {
        self.loop_state = Some(Box::new(super::event_loop::LoopState::for_test()));
    }

    /// Run the production `event_loop::step_loop` against the virtual app until `for_duration` elapses
    /// or the loop exits (intended for `tokio::time::pause()` deterministic timer tests).
    pub async fn run_production_loop_for(&mut self, for_duration: Duration) {
        let state = self.loop_state.get_or_insert_with(|| Box::new(super::event_loop::LoopState::for_test()));
        let deadline = tokio::time::Instant::now() + for_duration;
        let terminate = std::future::pending::<()>();
        let interrupt = std::future::pending::<()>();
        tokio::pin!(terminate);
        tokio::pin!(interrupt);
        loop {
            let mut timeout = std::pin::pin!(tokio::time::sleep_until(deadline));
            let stopped = tokio::select! {
                biased;
                done = super::event_loop::step_loop(
                    &mut self.app,
                    None,
                    &mut self.ui_rx,
                    &mut self.app_rx,
                    terminate.as_mut(),
                    interrupt.as_mut(),
                    state,
                ) => done,
                _ = &mut timeout => true,
            };
            if stopped {
                break;
            }
        }
    }

    /// Transcript blocks still in the live area (not yet committed to the scrollback).
    pub fn live_blocks(&self) -> usize {
        self.app.blocks.len() - self.app.committed
    }

    /// The markdown source received so far by the live (not yet committed) blocks: what a
    /// streaming answer holds, whether or not a notice card covers it on screen.
    pub fn live_source(&self) -> String {
        self.app.blocks[self.app.committed..].iter().filter_map(|b| b.source()).collect()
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

    /// Push a notice pre-aged by `age` (for deterministic expiry/deferral tests without sleeps).
    pub fn push_aged_notice(&mut self, msg: &str, age: Duration) {
        let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        self.app.notices.push((msg.into(), "info".into(), at));
    }

    /// Elapsed age of the oldest active notice card, if any.
    pub fn oldest_notice_age(&self) -> Option<Duration> {
        self.app.notices.iter().map(|(_, _, at)| at.elapsed()).max()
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
        self.app.select.active()
    }

    /// Run a keymap action as its key would.
    pub fn action(&mut self, a: &str) {
        self.app.run_action(a);
    }
}

impl Drop for Vt {
    fn drop(&mut self) {
        if let Some(startup) = self.startup.take() {
            startup.abort();
        }
        let _ = mare_tui::out::capture(false);
    }
}
