//! Terminal initialization and post-first-frame capability probing.

use super::caps::{PROBE_TIMEOUT, ProbeReply, hyperlinks_by_env, image_protocol, read_probe};
use super::term_guard::TermGuard;
use crate::app::*;

pub(in crate::app) struct TermInit {
    pub(in crate::app) width: u16,
    pub(in crate::app) height: u16,
    pub(in crate::app) margin: usize,
    pub(in crate::app) guard: TermGuard,
}

/// Open the tty, seed environment-based capabilities, enter raw/live mode, and start stdio capture.
pub(in crate::app) fn init_terminal(ui: &UiShared, config: &serde_json::Value) -> Result<TermInit> {
    // links and images by environment until the startup probe answers (SPEC §6.5.1 / §6.5.3)
    {
        let env = |k: &str| std::env::var(k).ok();
        ui.theme.write().unwrap().md.osc8 = hyperlinks_by_env(&env);
        mare_tui::image::set_protocol(image_protocol(config, &env, None));
    }
    // the terminal is opened here and kept until the TUI ends (raw mode, size, input)
    tty::open()?;
    let (width, height) = tty::size().unwrap_or((100, 40));
    // plugins lay out at the width the core draws at (the tmux / screen margin taken off)
    let margin = mare_tui::termcaps::line_end_margin(&|k| std::env::var(k).ok());
    ui.width.store(width.saturating_sub(margin as u16).max(1), std::sync::atomic::Ordering::Relaxed);
    ui.height.store(height, std::sync::atomic::Ordering::Relaxed);
    // the width rule from the environment until the probe's mode 2027 answer refines it
    mare_shared::style::set_width_method(mare_tui::termcaps::width_method(&|k| std::env::var(k).ok(), None));

    let guard = TermGuard::enter()?;
    // stdout/stderr writes from inside mare (plugin `print`, libraries, inherited child stdio)
    // are captured from here on and committed above the live area (SPEC §6.4.1 外部输出)
    mare_tui::capture::start();
    Ok(TermInit { width, height, margin, guard })
}

/// Start the post-first-frame terminal capability probe (OSC 11, DECRQM, kitty keyboard, DA1).
///
/// If `events` is already open (e.g. from the install screen) or probing is disabled via env,
/// publishes default capabilities immediately and ensures `events` is ready.
pub(in crate::app) fn start_probe(
    app: &mut App,
    events: &mut Option<tty::Events>,
) -> Option<tokio::task::JoinHandle<ProbeReply>> {
    // flavor = "auto": ask the terminal for its background (dark / light theme) on a
    // blocking thread — the loop keeps drawing; the key reader starts when it's done
    // one probe after the first frame (never before it): OSC 11 background for
    // flavor = "auto", DECRQM 2026/2027 + XTGETTCAP on known terminals, the kitty
    // keyboard flags query, the cursor position; fenced by DA1. The query goes out
    // through the write exit; replies are read on a blocking thread, and the key
    // reader starts when it's done (keys typed meanwhile are replayed)
    let cfg = app.host.kernel.config();
    let probe_enabled = std::env::var_os("MARE_NO_TERM_PROBE").is_none()
        && cfg.pointer("/terminal/probe/enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let osc11_cfg = cfg.pointer("/terminal/probe/background").and_then(|v| v.as_bool()).unwrap_or(true);
    let flavor = cfg.get("flavor").and_then(|v| v.as_str()).map(str::to_string);
    let osc11 =
        osc11_cfg && std::env::var_os("MARE_NO_OSC11").is_none() && flavor.as_deref().unwrap_or("auto") == "auto";
    // (Unix: written through the write exit and read from stdin; Windows: the same
    // query written and read through the console handles — see below)
    if events.is_some() {
        app.publish_caps(&Default::default());
        return None;
    }
    if probe_enabled {
        if cfg!(unix) {
            let wl = mare_tui::term_input::query_whitelisted(&|k| std::env::var(k).ok());
            mare_tui::out::write_own(mare_tui::term_input::probe_query(osc11, wl));
            return Some(tokio::task::spawn_blocking(read_probe));
        }
        if cfg!(windows) {
            // Windows: the same probe (background, DECRQM, kitty keyboard flags, cursor
            // position, DA1) through the raw console handles (Codex terminal_probe
            // Windows path), before the key reader starts so the replies aren't read as
            // keys; a console that doesn't answer OSC 11 has its color table
            let wl = mare_tui::term_input::query_whitelisted(&|k| std::env::var(k).ok());
            let query = mare_tui::term_input::probe_query(osc11, wl);
            return Some(tokio::task::spawn_blocking(move || {
                let buf = mare_tui::winprobe::probe(&query, PROBE_TIMEOUT).unwrap_or_default();
                let rgb = mare_tui::term_input::parse_osc11(&String::from_utf8_lossy(&buf))
                    .or_else(|| if osc11 { mare_tui::winprobe::console_background() } else { None });
                let typed = mare_tui::term_input::strip_replies(&buf);
                (rgb, mare_tui::term_input::parse_probe(&buf), typed)
            }));
        }
    }
    app.publish_caps(&Default::default());
    *events = tty::events().ok();
    None
}

/// Apply the completed terminal probe reply, emit `ui/background`, replay buffered keys, and
/// open the tty event stream.
pub(in crate::app) fn apply_probe_reply(
    app: &mut App,
    host: &Arc<Host>,
    guard: &TermGuard,
    reply: ProbeReply,
) -> Option<tty::Events> {
    let (rgb, probe, typed) = reply;
    // the live area's absolute position (scroll-region insertion), sync output,
    // truecolor, kitty keyboard (enabled only now that the terminal answered)
    if let Some(row) = probe.cursor_row {
        app.renderer.anchor(row);
    }
    if probe.sync == Some(false) {
        app.renderer.caps.sync = false;
    }
    let term_color = host.kernel.config().pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
    app.renderer.color =
        mare_shared::style::ColorMode::resolve(term_color.as_deref(), &|k| std::env::var(k).ok(), probe.truecolor);
    if probe.kitty.is_some() {
        guard.enable_kitty();
    }
    app.publish_caps(&probe);
    if let Some(rgb @ [r, g, b]) = rgb {
        let h = host.clone();
        // {dark, r, g, b}: themes pick a flavor and blend local backgrounds (SPEC §6.3.2)
        let ev = serde_json::json!({ "dark": is_dark(rgb), "r": r, "g": g, "b": b });
        tokio::task::spawn_local(async move {
            h.emit_json("ui/background", ev).await;
        });
    }
    if !typed.is_empty() {
        for k in decode_keys(&typed) {
            app.handle_key(k);
        }
    }
    tty::events().ok()
}
