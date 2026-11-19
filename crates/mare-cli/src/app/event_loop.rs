//! The main event loop (`run`), non-key events, the resume hint on exit.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use super::startup::boot::{BootOutcome, boot_host};
use super::startup::install_input::StartupInput;
use super::term::caps::ProbeReply;
use super::term::probe::{apply_probe_reply, init_terminal, start_probe};
use super::term::term_guard::{TermGuard, suspend};
use super::*;

#[cfg(unix)]
type AskpassGuard = Option<crate::askpass::Guard>;
#[cfg(not(unix))]
type AskpassGuard = ();

/// Cache sizes from the merged config (`perf` from init.lua, `MARE_PERF` or `--set`; SPEC §6.7):
/// `perf = { highlight_cache, markdown_cache, wrap_cache, preview_cache }`.
fn apply_perf(config: &serde_json::Value) {
    let perf = config.get("perf");
    if let Some(n) = perf.and_then(|p| p.get("highlight_cache")).and_then(|v| v.as_u64()) {
        mare_tui::highlight::set_cache_capacity(n as usize);
    }
    for c in [&mare_tui::render::cache::MARKDOWN, &mare_tui::render::cache::WRAP, &mare_tui::render::cache::PREVIEW] {
        if let Some(n) = perf.and_then(|p| p.get(format!("{}_cache", c.name()))).and_then(|v| v.as_u64()) {
            c.set_capacity(n as usize);
        }
    }
}

fn apply_host_config(app: &mut App, config: &serde_json::Value) {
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
    if let Some(list) = config.get("key_conflicts").and_then(|v| v.as_array().cloned()) {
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
    if let Some(b) = config.get("paste_burst").and_then(|v| v.as_bool()) {
        app.burst_enabled = b;
    }
    apply_perf(config);
}

fn init_app(
    host: &Arc<Host>,
    ui: &Arc<UiShared>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    boot_input: Option<Box<StartupInput>>,
    term: &super::term::probe::TermInit,
    initial_prompt: Option<String>,
) -> App {
    let (term_w, term_h, margin) = (term.width, term.height, term.margin);
    let (w, h) = boot_input.as_ref().map(|input| (input.width, input.height)).unwrap_or((term_w, term_h));
    ui.width.store(w.saturating_sub(margin as u16).max(1), std::sync::atomic::Ordering::Relaxed);
    ui.height.store(h, std::sync::atomic::Ordering::Relaxed);
    let mut app = App::new(host.clone(), ui.clone(), app_tx, w, h);
    if let Some(input) = boot_input {
        // what was typed on the install screen stays in the input box (nothing was sent)
        app.editor.replace_editor(input.editor);
        app.sync_editor_state();
        app.renderer = input.renderer;
    }
    app.renderer.height = h as usize;
    app.margin = margin;
    app.width = app.layout_width(w) as usize;
    mare_shared::profile::mark("app state");
    // one short line per startup failure (SPEC §3.3, §3.6); the tracebacks are in /plugins
    for (p, level) in host.startup_notices() {
        app.notices.push((p, level.into(), Instant::now()));
    }
    // ambiguous bindings are a configuration error, reported at load (SPEC §8.1 part two)
    for m in app.ambiguous_keys() {
        host.kernel.add_problem(m.clone());
        app.notices.push((m, "error".into(), Instant::now()));
    }
    // the command-line prompt goes once trust and session startup finish after the first frame
    if let Some(prompt) = initial_prompt {
        app.startup_prompt(prompt);
    }
    apply_host_config(&mut app, &host.kernel.config());
    app
}

/// Non-key terminal events (paste, focus, resize).
pub(super) fn handle_event(app: &mut App, ui: &UiShared, ev: Event) {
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

fn loop_now() -> Instant {
    tokio::time::Instant::now().into_std()
}

fn render_frame(
    app: &mut App,
    frame_log: &mut Option<std::fs::File>,
    sched: &mut mare_tui::schedule::Schedule,
    dirty: &mut bool,
    urgent: &mut bool,
) {
    let t0 = loop_now();
    app.render();
    let took = loop_now().saturating_duration_since(t0);
    if let Some(f) = frame_log.as_mut() {
        let _ = writeln!(f, "{}", took.as_micros());
    }
    if took > mare_tui::schedule::FRAME {
        // slow-frame ring for /profile (jcode TUI_SLOW_FRAME)
        mare_shared::profile::slow_frame(took, app.frame_summary());
    }
    sched.drawn(loop_now());
    // captured output beyond this frame's 8 lines goes out in the next frames
    *dirty = mare_tui::capture::pending() > 0;
    *urgent = false;
}

fn on_first_frame(
    app: &mut App,
    host: &Arc<Host>,
    ui: &Arc<UiShared>,
    had_boot_frame: bool,
    events: &mut Option<tty::Events>,
    startuptime: &Option<PathBuf>,
) -> (AskpassGuard, Option<tokio::task::JoinHandle<ProbeReply>>) {
    app.reflow.initial(app.width);
    app.warn_key_conflicts();
    mare_shared::profile::mark(if had_boot_frame { "application frame" } else { "first frame" });
    // before any tool process can start: sudo prompts come back to the TUI's
    // masked input box (SPEC §6.8); other sessions can reach this one (SPEC §5.11)
    #[cfg(unix)]
    let askpass = crate::askpass::serve(host.clone()).map_err(|e| tracing::warn!("askpass unavailable: {e}")).ok();
    #[cfg(not(unix))]
    let askpass = ();
    crate::start_peer(host);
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
        // ui/ready once the first frame is drawn (a startup block that lifts later sends it then)
        crate::app::startup::gate::finish_startup(&h).await;
    });
    tokio::task::spawn_blocking(mare_tui::highlight::preload);
    let bg_query = start_probe(app, events);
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
    (askpass, bg_query)
}

pub(crate) struct LoopState {
    events: Option<tty::Events>,
    esc_join: mare_tui::term_input::EscJoin,
    bg_query: Option<tokio::task::JoinHandle<ProbeReply>>,
    sched: mare_tui::schedule::Schedule,
    anim_at: Instant,
    urgent: bool,
    dirty: bool,
    ready_sent: bool,
    gc_done: bool,
    frame_log: Option<std::fs::File>,
    askpass: AskpassGuard,
    had_boot_frame: bool,
    startuptime: Option<PathBuf>,
    shutdown_code: Option<i32>,
}

impl LoopState {
    pub(crate) fn for_test() -> Self {
        let now = loop_now();
        Self {
            events: None,
            esc_join: mare_tui::term_input::EscJoin::default(),
            bg_query: None,
            sched: mare_tui::schedule::Schedule::new(now),
            anim_at: now + mare_tui::schedule::IDLE,
            urgent: false,
            dirty: false,
            ready_sent: true,
            gc_done: false,
            frame_log: None,
            askpass: Default::default(),
            had_boot_frame: false,
            startuptime: None,
            shutdown_code: None,
        }
    }
}

fn drain_tty_events(app: &mut App, state: &mut LoopState, first_ev: Option<std::io::Result<Event>>) -> bool {
    let mut ev = first_ev;
    // handle every input event that is already available before the next frame,
    // so a burst of keys costs one redraw, not one per key
    loop {
        match ev {
            Some(Ok(Event::Key(k))) => {
                let now = loop_now();
                state.sched.activity(now);
                state.anim_at = state.anim_at.min(now + mare_tui::schedule::ANIMATE);
                state.urgent = true;
                state.gc_done = false;
                for k in state.esc_join.push(k, now) {
                    app.handle_key(k);
                }
            }
            // a terminal's reply to a query (CSI / OSC / DCS) is no input
            Some(Ok(reply)) if reply.is_escape() => {}
            Some(Ok(other)) => {
                for k in state.esc_join.flush() {
                    app.handle_key(k);
                }
                handle_event(app, &app.ui.clone(), other)
            }
            // EOF or EIO on stdin: the terminal is gone (a hangup without SIGHUP) —
            // quit as on SIGHUP (no liveness polling, SPEC §6.4.1)
            Some(Err(_)) | None => return true,
        }
        if app.quit || app.suspend_requested {
            break;
        }
        let Some(es) = state.events.as_mut() else { break };
        match futures_util::FutureExt::now_or_never(es.next()) {
            Some(next) => ev = next,
            None => break,
        }
    }
    false
}

fn handle_app_msg(app: &mut App, msg: AppMsg) {
    match msg {
        AppMsg::StartupReady => app.startup_ready(),
        AppMsg::StartupFailed(error, kind) => app.startup_failed(error, kind),
        AppMsg::StartupRecovered => app.startup_recovered(),
        AppMsg::SetEditor(text) => {
            app.ed().set_text(&text);
            app.sync_editor_state();
        }
        AppMsg::Caps(caps) => app.apply_caps(caps),
        AppMsg::CommitReady(id, lines) => app.commit_ready(id, lines),
        AppMsg::Completions(seq, items) => app.apply_completions(seq, items),
    }
}

async fn shutdown(app: &mut App, host: &Arc<Host>, guard: TermGuard) {
    if app.transcript.is_open() {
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
    let hint = resume_hint(host).await;
    drop(guard);
    let h2 = host.clone();
    crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::HostShutdown);
    h2.shutdown().await;
    crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::RuntimeDrain);
    if let Some(h) = hint {
        println!("{h}");
    }
}

/// Single step of the production event loop: renders a pending frame when the schedule allows,
/// then awaits the next terminal/command/animation event. Returns `true` when the loop should exit.
pub(crate) async fn step_loop(
    app: &mut App,
    guard: Option<&TermGuard>,
    ui_rx: &mut mpsc::UnboundedReceiver<UiCmd>,
    app_rx: &mut mpsc::UnboundedReceiver<AppMsg>,
    mut terminate: Pin<&mut impl Future<Output = ()>>,
    mut interrupt: Pin<&mut impl Future<Output = ()>>,
    state: &mut LoopState,
) -> bool {
    let host = app.host.clone();
    let ui = app.ui.clone();
    // frames wait while the startup probe is in flight: its cursor-position reply must match
    // the live-area row the cursor was on when the query was queued
    if state.dirty && state.bg_query.is_none() && state.sched.can_draw(loop_now(), state.urgent, mare_tui::out::busy())
    {
        render_frame(app, &mut state.frame_log, &mut state.sched, &mut state.dirty, &mut state.urgent);
        if !state.ready_sent {
            // first frame drawn: startup-to-input ends here (SPEC §3.2.1 phase 3)
            state.ready_sent = true;
            let (askpass, query) =
                on_first_frame(app, &host, &ui, state.had_boot_frame, &mut state.events, &state.startuptime);
            state.askpass = askpass;
            state.bg_query = query;
        }
    }
    if app.quit {
        crate::signals::begin_forceable_shutdown(state.shutdown_code.unwrap_or(0));
        return true;
    }
    if app.suspend_requested {
        app.suspend_requested = false;
        if let Some(guard) = guard {
            suspend(app, guard);
        }
        state.dirty = true;
        return false;
    }
    // idle housekeeping: one full Lua GC shortly after activity stops (SPEC §6.7; caches are
    // bounded, so there is no hibernation — SPEC lists it as not adopted)
    let now = loop_now();
    state.sched.set_focused(ui.focused.load(std::sync::atomic::Ordering::Relaxed));
    if !state.gc_done && app.working.is_none() && state.sched.idle_for(now) > Duration::from_secs(3) {
        state.gc_done = true;
        let _ = host.lua().gc_collect();
    }
    let animating = app.animating() || !app.notices.is_empty();
    let writer_busy = mare_tui::out::busy();
    let redraw_in = state.sched.frame_delay(now);
    let reflow_next = if !app.transcript.is_open() { app.reflow.next() } else { None };
    let reflow_pending = reflow_next.is_some();
    let reflow_at = reflow_next.unwrap_or(now);
    let esc_at = state.esc_join.deadline();
    tokio::select! {
        // input first: typing must never wait behind streaming output (SPEC §6.8)
        biased;
        ev = async {
            match state.events.as_mut() {
                Some(e) => e.next().await,
                None => std::future::pending().await,
            }
        } => {
            if drain_tty_events(app, state, ev) {
                return true;
            }
            state.dirty = true;
        }
        _ = &mut terminate => {
            state.shutdown_code = Some(0);
            app.quit = true;
        }
        _ = &mut interrupt => {
            state.shutdown_code = Some(130);
            app.quit = true;
        }
        res = async {
            match state.bg_query.as_mut() {
                Some(j) => j.await,
                None => std::future::pending().await,
            }
        } => {
            state.bg_query = None;
            state.events = apply_probe_reply(app, &host, guard.expect("probe only runs with TermGuard"), res.unwrap_or_default());
            state.dirty = true;
        }
        Some(cmd) = ui_rx.recv() => {
            let now = loop_now();
            state.sched.activity(now);
            state.anim_at = state.anim_at.min(now + mare_tui::schedule::ANIMATE);
            state.gc_done = false;
            app.handle_cmd(cmd);
            while let Ok(c) = ui_rx.try_recv() {
                app.handle_cmd(c);
            }
            state.dirty = true;
        }
        Some(msg) = app_rx.recv() => {
            handle_app_msg(app, msg);
            state.dirty = true;
        }
        // resize reflow: rebuild committed history at the settled width, then repaint once
        // more (deferred while the Ctrl+T transcript owns the alternate screen)
        _ = tokio::time::sleep_until(reflow_at.into()), if reflow_pending => {
            let now = loop_now();
            match app.reflow.take_due(now, app.width) {
                Some(mare_tui::reflow::Due::Rebuild) => app.rebuild_history(),
                Some(mare_tui::reflow::Due::Repaint) => app.renderer.erase(),
                None => {}
            }
            state.dirty = true;
        }
        // a lone ESC that no sequence followed: now it's the Esc key
        _ = tokio::time::sleep_until(esc_at.unwrap_or(now).into()), if esc_at.is_some() => {
            for k in state.esc_join.flush() {
                app.handle_key(k);
            }
            state.urgent = true;
            state.dirty = true;
        }
        _ = tokio::time::sleep_until(state.anim_at.into()), if animating => {
            app.frame = app.frame.wrapping_add(1);
            state.dirty = true;
            let now = loop_now();
            // reduce_motion: nothing animates; the working line's elapsed seconds still tick
            state.anim_at = if app.reduce_motion {
                now + Duration::from_secs(1)
            } else {
                now + state.sched.animation_interval(now, app.working.is_some())
            };
        }
        _ = mare_tui::capture::arrived() => {
            state.dirty = true;
        }
        // a picture finished preprocessing: the next frame draws it in its reserved rows
        _ = mare_tui::image::ready() => {
            app.transcript.invalidate_cache();
            if mare_tui::image::take_replay_pending() {app.reflow.invalidated(loop_now());}
            state.dirty = true;
        }
        // backpressure: the previous frame is still being written — wait for the writer
        _ = mare_tui::out::drained(), if state.dirty && writer_busy => {}
        _ = tokio::time::sleep(redraw_in), if state.dirty && !writer_busy && state.bg_query.is_none() => {}
    }
    false
}

async fn run_loop(
    app: &mut App,
    guard: &TermGuard,
    ui_rx: &mut mpsc::UnboundedReceiver<UiCmd>,
    app_rx: &mut mpsc::UnboundedReceiver<AppMsg>,
    mut terminate: Pin<&mut impl Future<Output = ()>>,
    mut interrupt: Pin<&mut impl Future<Output = ()>>,
    state: &mut LoopState,
) {
    while !step_loop(app, Some(guard), ui_rx, app_rx, terminate.as_mut(), interrupt.as_mut(), state).await {}
}

pub async fn run(opts: HostOptions, initial_prompt: Option<String>, startuptime: Option<PathBuf>) -> Result<i32> {
    let ui = UiShared::new();
    let (tx, mut ui_rx) = mpsc::unbounded_channel();
    *ui.tx.write().unwrap() = Some(tx);
    let term = init_terminal(&ui, &opts.config)?;

    let terminate = crate::signals::terminate();
    tokio::pin!(terminate);
    let interrupt = crate::signals::interrupt();
    tokio::pin!(interrupt);

    let (host, boot_input, boot_events) =
        match boot_host(opts, &ui, &term, &startuptime, terminate.as_mut(), interrupt.as_mut()).await? {
            BootOutcome::Ready { host, boot_input, boot_events } => (host, boot_input, boot_events),
            BootOutcome::Exit(code) => {
                drop(term.guard);
                return Ok(code);
            }
        };

    // sudo prompts come back to the TUI's masked input box (SPEC §6.8)
    mare_shared::profile::mark("host ready");
    // keymap comes entirely from Lua (mare.keymap.set — defaults included); later changes
    // arrive as UiCmd::SetBindings
    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    let had_boot_frame = boot_input.is_some();
    let mut app = init_app(&host, &ui, app_tx, boot_input, &term, initial_prompt);
    let guard = term.guard;

    // UI output queued while plugins loaded (welcome line, widgets, status) belongs in the very
    // first frame, not one frame-interval later
    while let Ok(c) = ui_rx.try_recv() {
        app.handle_cmd(c);
    }

    // created after the first frame: the terminal background query (OSC 11) must finish before
    // anything else reads the tty, and must not delay the first frame (SPEC §3.2.1, §6.3.1)
    // frame scheduling: ≤ 60 fps, input renders at once, backpressure from the write exit, the
    // timed (animation) redraw slows when idle or unfocused (SPEC §6.4.1 / §6.7)
    // askpass (sudo prompts) and the peer socket write files and bind sockets — tens of ms on
    // macOS — so they start right after the first frame (below), not before it (SPEC §3.2.1)
    // MARE_FRAME_LOG=<file>: one render duration (µs) per line, for `just bench`
    let mut state = LoopState {
        events: boot_events,
        esc_join: mare_tui::term_input::EscJoin::default(),
        bg_query: None,
        sched: mare_tui::schedule::Schedule::new(loop_now()),
        anim_at: loop_now(),
        urgent: false,
        dirty: true,
        ready_sent: false,
        gc_done: false,
        frame_log: std::env::var_os("MARE_FRAME_LOG").and_then(|p| std::fs::File::create(p).ok()),
        askpass: Default::default(),
        had_boot_frame,
        startuptime,
        shutdown_code: None,
    };

    run_loop(&mut app, &guard, &mut ui_rx, &mut app_rx, terminate.as_mut(), interrupt.as_mut(), &mut state).await;

    drop(state.askpass);
    shutdown(&mut app, &host, guard).await;
    Ok(0)
}

/// The line printed on exit (Claude Code "Resume this session with: claude --resume <id>",
/// Codex, Kimi): only for a session that is on disk — nothing for `--no-session` or a session
/// that never got a message.
pub(crate) async fn resume_hint(host: &Host) -> Option<String> {
    let s = host.service_table("session")?;
    let info = s.get::<mlua::Function>("info").ok()?;
    let mlua::Value::Table(t) = info.call_async::<mlua::Value>(s).await.ok()? else {
        return None;
    };
    let path = t.get::<Option<String>>("path").ok().flatten()?;
    if t.get::<Option<bool>>("ephemeral").ok().flatten().unwrap_or(false) || !std::path::Path::new(&path).exists() {
        return None;
    }
    let id = t.get::<Option<String>>("id").ok().flatten()?;
    Some(format!("Resume this session with: mare -r {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_from_the_merged_config_sets_the_cache_caps() {
        let cache = &mare_tui::render::cache::PREVIEW;
        apply_perf(&serde_json::json!({ "perf": { "preview_cache": 1 } }));
        cache.get_or_insert(1, Vec::new);
        cache.get_or_insert(2, Vec::new);
        assert_eq!(cache.len(), 1, "preview_cache = 1 keeps one entry");
        apply_perf(&serde_json::json!({ "perf": { "preview_cache": 0 } }));
        assert_eq!(cache.len(), 0, "0 turns the cache off");
        apply_perf(&serde_json::json!({ "perf": { "preview_cache": 256 } }));
    }
}
