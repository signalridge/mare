//! The main event loop (`run`), non-key events, the resume hint on exit.

use super::startup::install_input::StartupInput;
use super::term::caps::{ProbeReply, hyperlinks_by_env, image_protocol, read_probe};
use super::term::term_guard::{TermGuard, suspend};
use super::*;

/// Replay bytes typed during the background query as key presses (text, Enter, Tab, Backspace).
fn replay_keys(app: &mut App, bytes: &[u8]) {
    for k in decode_keys(bytes) {
        app.handle_key(k);
    }
}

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
    let interrupt = crate::signals::interrupt();
    tokio::pin!(interrupt);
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
            _ = &mut terminate => {
                crate::signals::begin_forceable_shutdown(0);
                drop(guard);
                return Ok(0);
            }
            _ = &mut interrupt => {
                crate::signals::begin_forceable_shutdown(130);
                drop(guard);
                return Ok(130);
            }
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
    // arrive as UiCmd::SetBindings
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
    apply_perf(&host.kernel.config());
    // MARE_FRAME_LOG=<file>: one render duration (µs) per line, for `just bench`
    let mut frame_log = std::env::var_os("MARE_FRAME_LOG").and_then(|p| std::fs::File::create(p).ok());
    let mut input_closed = false;
    // SIGTERM / SIGHUP: leave through the normal quit path (terminal restored, app/shutdown)
    // UI output queued while plugins loaded (welcome line, widgets, status) belongs in the very
    // first frame, not one frame-interval later
    while let Ok(c) = ui_rx.try_recv() {
        app.handle_cmd(c);
    }
    let mut shutdown_code = None;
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
            crate::signals::begin_forceable_shutdown(shutdown_code.unwrap_or(0));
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
        let reflow_next = if !app.transcript.is_open() { app.reflow.next() } else { None };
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
                shutdown_code = Some(0);
                app.quit = true;
            }
            _ = &mut interrupt => {
                shutdown_code = Some(130);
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
                    AppMsg::SetEditor(text) => app.editor.set_text(&text),
                    AppMsg::Caps(caps) => app.apply_caps(caps),
                    AppMsg::CommitReady(id, lines) => app.commit_ready(id, lines),
                    AppMsg::Completions(seq, items) => app.completion.apply(seq, items),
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
                app.transcript.invalidate_cache();
                if mare_tui::image::take_replay_pending() {app.reflow.invalidated(Instant::now());}
                dirty = true;
            }
            // backpressure: the previous frame is still being written — wait for the writer
            _ = mare_tui::out::drained(), if dirty && writer_busy => {}
            _ = tokio::time::sleep(redraw_in), if dirty && !writer_busy && bg_query.is_none() => {}
        }
    }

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
pub(super) async fn resume_hint(host: &Host) -> Option<String> {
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
