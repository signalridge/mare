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
    // links and images by environment until the startup probe answers
    {
        let env = mare_shared::term_env::var;
        ui.theme.write().unwrap().md.osc8 = hyperlinks_by_env(&env);
        mare_tui::image::set_protocol(image_protocol(config, &env, None));
    }
    // the terminal is opened here and kept until the TUI ends (raw mode, size, input)
    tty::open()?;
    let (width, height) = match tty::window_size() {
        Ok(ws) => {
            if let (Some(pw), Some(ph)) = (ws.pixel_width, ws.pixel_height)
                && ws.cols > 0
                && ws.rows > 0
            {
                let (cw, ch) = mare_tui::image::cell_size_from_terminal_pixels(pw, ph, ws.cols, ws.rows);
                if cw > 0 && ch > 0 {
                    mare_tui::image::set_cell_px(cw, ch);
                }
            }
            (ws.cols, ws.rows)
        }
        Err(_) => (100, 40),
    };
    // plugins lay out at the width the core draws at (the tmux / screen margin taken off)
    let margin = mare_tui::termcaps::line_end_margin(&mare_shared::term_env::var);
    ui.width.store(width.saturating_sub(margin as u16).max(1), std::sync::atomic::Ordering::Relaxed);
    ui.height.store(height, std::sync::atomic::Ordering::Relaxed);
    // the width rule from the environment until the probe's mode 2027 answer refines it
    mare_shared::style::set_width_method(mare_tui::termcaps::width_method(&mare_shared::term_env::var, None));
    mare_shared::style::set_bce(mare_tui::termcaps::supports_bce_ech(&mare_shared::term_env::var));

    let guard = TermGuard::enter()?;
    // stdout/stderr writes from inside mare (plugin `print`, libraries, inherited child stdio)
    // are captured from here on and committed above the live area
    mare_tui::capture::start();
    Ok(TermInit { width, height, margin, guard })
}

fn probe_settings(host: &Host) -> (bool, bool) {
    let cfg = host.kernel.config();
    let probe_enabled = mare_shared::term_env::var("MARE_NO_TERM_PROBE").is_none()
        && cfg.pointer("/terminal/probe/enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let osc11_cfg = cfg.pointer("/terminal/probe/background").and_then(|v| v.as_bool()).unwrap_or(true);
    let flavor = cfg.get("flavor").and_then(|v| v.as_str()).map(str::to_string);
    let osc11 = osc11_cfg
        && mare_shared::term_env::var("MARE_NO_OSC11").is_none()
        && flavor.as_deref().unwrap_or("auto") == "auto";
    (probe_enabled, osc11)
}

/// Coalesce bursts of DEC 2031 (`CSI ?997;Pn n`) notifications into one OSC 11 re-query.
pub(in crate::app) const THEME_OSC11_COALESCE_DELAY: Duration = Duration::from_millis(100);

/// Windows Terminal lacks DEC 2031 notifications; poll its background periodically as a fallback.
pub(in crate::app) const WINDOWS_APPEARANCE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// DEC 2031 (`CSI ?997;Pn n`) polarity outranks OSC 11 luminance when present (e.g. multiplexers).
pub(in crate::app) fn resolve_background_dark(reported_theme_dark: Option<bool>, rgb: [u8; 3]) -> bool {
    reported_theme_dark.unwrap_or_else(|| is_dark(rgb))
}

/// Whether periodic Windows appearance polling should be armed (Windows Terminal or legacy
/// conhost, while probe/OSC 11 is enabled and no DEC 2031 report has arrived).
pub(in crate::app) fn should_poll_windows_appearance(
    is_windows: bool,
    has_wt_session: bool,
    term_kind: mare_tui::termdetect::TermKind,
    probe_enabled: bool,
    osc11: bool,
    saw_dec2031: bool,
    handed_off: bool,
) -> bool {
    is_windows
        && !handed_off
        && probe_enabled
        && osc11
        && !saw_dec2031
        && (has_wt_session || term_kind == mare_tui::termdetect::TermKind::LegacyConhost)
}

fn emit_background(host: &Arc<Host>, dark: bool, [r, g, b]: [u8; 3]) {
    let h = host.clone();
    // {dark, r, g, b}: themes pick a flavor and blend local backgrounds
    let ev = serde_json::json!({ "dark": dark, "r": r, "g": g, "b": b });
    tokio::task::spawn_local(async move {
        h.emit_json("ui/background", ev).await;
    });
}

fn arm_windows_appearance_poll(app: &mut App, now: Instant) {
    let (probe_enabled, osc11) = probe_settings(&app.host);
    let term_kind = mare_tui::termdetect::detect(&mare_shared::term_env::var);
    let has_wt = mare_shared::term_env::var("WT_SESSION").is_some();
    if should_poll_windows_appearance(
        cfg!(windows),
        has_wt,
        term_kind,
        probe_enabled,
        osc11,
        app.probe_state.theme_dark.is_some(),
        mare_tui::modes::handed_off(),
    ) {
        app.win_appearance_due.get_or_insert(now + WINDOWS_APPEARANCE_POLL_INTERVAL);
    } else {
        app.win_appearance_due = None;
    }
}

/// Start the post-first-frame terminal capability probe (OSC 11, DECRQM, kitty keyboard, DA1).
///
/// If `events` is already open or probing is disabled via env, publishes default capabilities
/// immediately and ensures `events` is ready.
pub(in crate::app) fn start_probe(
    app: &mut App,
    events: &mut Option<tty::Events>,
) -> Option<tokio::task::JoinHandle<ProbeReply>> {
    super::a11y::start_a11y_probe(app);
    let (probe_enabled, osc11) = probe_settings(&app.host);
    // (Unix: written through the write exit and read from stdin; Windows: the same
    // query written and read through the console handles — see below)
    if events.is_some() {
        app.publish_caps(&app.probe_state.clone());
        return None;
    }
    if probe_enabled {
        let env = mare_shared::term_env::var;
        let wl = mare_tui::term_input::query_whitelisted(&env);
        let scheme_owner = osc11 && mare_tui::term_input::multiplexer_owns_color_scheme(&env);
        let query = mare_tui::term_input::probe_query(osc11, wl, scheme_owner);
        if cfg!(unix) {
            mare_tui::out::write_own(query);
            return Some(tokio::task::spawn_blocking(read_probe));
        }
        if cfg!(windows) {
            // Windows: the same probe (background, DECRQM, kitty keyboard flags, cursor
            // position, DA1) through the raw console handles, before the key reader starts so
            // the replies aren't read as keys; a console that doesn't answer OSC 11 has its color table
            return Some(tokio::task::spawn_blocking(move || {
                let buf = mare_tui::winprobe::probe(&query, PROBE_TIMEOUT).unwrap_or_default();
                let rgb = mare_tui::term_input::parse_osc11(&String::from_utf8_lossy(&buf))
                    .or_else(|| if osc11 { mare_tui::winprobe::console_background() } else { None });
                let (typed, tail) = mare_tui::term_input::strip_replies_with_tail(&buf);
                (rgb, mare_tui::term_input::parse_probe(&buf), typed, tail)
            }));
        }
    }
    app.publish_caps(&app.probe_state.clone());
    if cfg!(unix)
        && app.probe_state.kitty.is_none()
        && mare_shared::ansi::supports_tmux_modify_other_keys(mare_shared::term_env::var)
    {
        mare_tui::modes::enable_modify_other_keys();
    }
    arm_windows_appearance_poll(app, app_now());
    match tty::events() {
        Ok(ev) => *events = Some(ev),
        Err(_) => {
            *events = None;
            app.quit = true;
        }
    }
    None
}

/// Merge an incremental or full probe result into `app.probe_state` and apply all side effects
/// (cursor anchor, sync output, truecolor, kitty keyboard push, cell_px, `ui/caps`, `ui/background`).
pub(in crate::app) fn apply_probe_update(
    app: &mut App,
    host: &Arc<Host>,
    guard: Option<&TermGuard>,
    rgb: Option<[u8; 3]>,
    delta: mare_tui::term_input::Probe,
    saw_da1: bool,
) {
    if delta.sync.is_some() {
        app.probe_state.sync = delta.sync;
    }
    if delta.grapheme.is_some() {
        app.probe_state.grapheme = delta.grapheme;
    }
    if delta.grapheme_set.is_some() {
        app.probe_state.grapheme_set = delta.grapheme_set;
    }
    // asked under two names (`RGB`, `Tc`): one that is not known does not undo the other
    if delta.truecolor.is_some() && app.probe_state.truecolor != Some(true) {
        app.probe_state.truecolor = delta.truecolor;
    }
    if delta.kitty.is_some() {
        app.probe_state.kitty = delta.kitty;
    }
    if delta.cursor_row.is_some() {
        app.probe_state.cursor_row = delta.cursor_row;
    }
    if delta.xtversion.is_some() {
        app.probe_state.xtversion = delta.xtversion;
    }
    if !delta.da1.is_empty() {
        app.probe_state.da1 = delta.da1;
    }
    if let Some((w, h)) = delta.cell_px
        && w > 0
        && h > 0
    {
        app.probed_cell_px = Some((w, h));
    }
    let cfg = host.kernel.config();
    let is_iterm2 = super::caps::is_iterm2_terminal(&cfg, &mare_shared::term_env::var, &app.probe_state);
    if let Some(resolved) = mare_tui::image::resolve_cell_px(is_iterm2, app.tty_cell_px, app.probed_cell_px) {
        app.probe_state.cell_px = Some(resolved);
    }
    let scheme_owner = mare_tui::term_input::multiplexer_owns_color_scheme(&mare_shared::term_env::var);
    if let Some(dark) = delta.theme_dark {
        if scheme_owner {
            app.probe_state.theme_dark = Some(dark);
        }
        app.win_appearance_due = None;
    }
    if saw_da1 || !app.probe_state.da1.is_empty() {
        app.probe_complete = true;
    }

    let probe = app.probe_state.clone();
    // the live area's absolute position (scroll-region insertion), sync output,
    // truecolor, kitty keyboard (enabled only now that the terminal answered)
    if let Some(row) = delta.cursor_row {
        app.renderer.anchor(row);
    }
    if probe.sync == Some(false) {
        app.renderer.caps.sync = false;
    }
    let term_color = host.kernel.config().pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
    app.renderer.color =
        mare_shared::style::ColorMode::resolve(term_color.as_deref(), &mare_shared::term_env::var, probe.truecolor);
    if probe.kitty.is_some()
        && let Some(guard) = guard
    {
        guard.enable_kitty();
    } else if cfg!(unix)
        && app.probe_complete
        && probe.kitty.is_none()
        && mare_shared::ansi::supports_tmux_modify_other_keys(mare_shared::term_env::var)
        && let Some(guard) = guard
    {
        guard.enable_modify_other_keys();
    }
    let img_gen_before = mare_tui::image::generation();
    app.publish_caps(&probe);
    if mare_tui::image::generation() != img_gen_before {
        app.transcript.invalidate_cache();
        app.reflow.invalidated(tokio::time::Instant::now().into_std());
    }
    let (_, osc11) = probe_settings(host);
    if osc11 {
        if let Some(rgb) = rgb {
            if delta.theme_dark.is_none() {
                app.last_win_console_bg = Some(rgb);
            }
            let dark = delta.theme_dark.unwrap_or_else(|| resolve_background_dark(app.probe_state.theme_dark, rgb));
            emit_background(host, dark, rgb);
        } else if let Some(dark) = delta.theme_dark {
            // DEC 2031 without an RGB reply (startup or live): emit polarity immediately and
            // coalesce a follow-up OSC 11 query so supporting terminals supply exact RGB.
            emit_background(host, dark, if dark { [0, 0, 0] } else { [255, 255, 255] });
            schedule_theme_osc11_refresh(app, app_now());
        }
    }
}

/// Apply the completed terminal probe reply, emit `ui/background`, replay buffered events
/// (preserving bracketed paste and focus transitions), and open the tty event stream.
pub(in crate::app) fn apply_probe_reply(
    app: &mut App,
    host: &Arc<Host>,
    guard: &TermGuard,
    reply: ProbeReply,
) -> Option<tty::Events> {
    let (rgb, probe, typed, tail) = reply;
    let saw_da1 = !probe.da1.is_empty();
    apply_probe_update(app, host, Some(guard), rgb, probe, saw_da1);
    if cfg!(unix)
        && app.probe_state.kitty.is_none()
        && mare_shared::ansi::supports_tmux_modify_other_keys(mare_shared::term_env::var)
    {
        guard.enable_modify_other_keys();
    }
    arm_windows_appearance_poll(app, app_now());
    if !typed.is_empty() {
        for ev in decode_events(&typed) {
            match ev {
                Event::Key(k) => app.handle_key(k),
                other => super::super::event_loop::handle_event(app, &app.ui.clone(), other),
            }
        }
    }
    match tty::events_with_seed(&tail) {
        Ok(ev) => Some(ev),
        Err(_) => {
            app.quit = true;
            None
        }
    }
}

/// Route a late or re-probed terminal escape reply arriving in-band on `tty::Events`.
pub(in crate::app) fn apply_inband_escape(app: &mut App, guard: Option<&TermGuard>, ev: &Event) -> bool {
    let Some(parsed) = mare_tui::term_input::parse_escape_event(ev) else {
        return false;
    };
    let host = app.host.clone();
    let is_theme_report = parsed.probe.theme_dark.is_some();
    apply_probe_update(app, &host, guard, parsed.rgb, parsed.probe, parsed.saw_da1);
    if is_theme_report {
        // Live DEC 2031 reports only signal dark vs light; coalesce bursts over 100ms into a
        // single follow-up OSC 11 query for exact RGB.
        schedule_theme_osc11_refresh(app, app_now());
    }
    true
}

#[cfg(any(test, feature = "test-support"))]
/// Route a split in-band terminal reply reassembled by `EscJoin` (`OSC 11`, `DCS`, `APC`, `CSI`
/// probe replies, and `CSI row;col R` cursor-position reports).
pub(in crate::app) fn apply_inband_reply_bytes(app: &mut App, guard: Option<&TermGuard>, bytes: &[u8]) {
    let osc11_rgb = mare_tui::term_input::parse_osc11(&String::from_utf8_lossy(bytes));
    let mut probe = mare_tui::term_input::parse_probe(bytes);
    let saw_da1 = !probe.da1.is_empty();
    if let Some(row) = probe.cursor_row.take() {
        app.handle_cpr_reply(row);
    }
    if osc11_rgb.is_some() || saw_da1 || probe != mare_tui::term_input::Probe::default() {
        let host = app.host.clone();
        apply_probe_update(app, &host, guard, osc11_rgb, probe, saw_da1);
    }
}

/// Schedule (or reset) a 100ms-coalesced follow-up OSC 11 background query after a DEC 2031 report.
pub(in crate::app) fn schedule_theme_osc11_refresh(app: &mut App, now: Instant) {
    if mare_tui::modes::handed_off() {
        return;
    }
    let (probe_enabled, osc11) = probe_settings(&app.host);
    if !probe_enabled || !osc11 {
        return;
    }
    app.theme_osc11_due = Some(now + THEME_OSC11_COALESCE_DELAY);
}

/// Another terminal answers from now on: forget what the last one said and what was derived from
/// it, back to what [`init_terminal`] knows before the startup probe.
pub(in crate::app) fn forget_probe(app: &mut App) {
    let env = mare_shared::term_env::var;
    app.probe_state = Default::default();
    app.probe_state.cell_px = app.tty_cell_px;
    app.probed_cell_px = None;
    app.probe_complete = false;
    app.theme_osc11_due = None;
    app.renderer.caps = Default::default();
    if app.tty_cell_px.is_none() {
        mare_tui::image::reset_cell_px();
    }
    mare_shared::style::set_width_method(mare_tui::termcaps::width_method(&env, None));
    app.publish_caps(&app.probe_state.clone());
}

/// If the startup probe timed out before receiving DA1, send one non-blocking in-band re-probe
/// when the terminal regains focus or resizes (replies route through [`apply_inband_escape`]).
pub(in crate::app) fn maybe_reprobe_inband(app: &mut App) {
    if !cfg!(unix) || mare_tui::modes::handed_off() || app.probe_complete || app.late_reprobed {
        return;
    }
    reprobe_inband_full(app);
}

/// Ask the terminal everything the startup probe asks, without waiting: the replies route through
/// [`apply_inband_escape`]. `false`: probing is off.
pub(in crate::app) fn reprobe_inband_full(app: &mut App) -> bool {
    let (probe_enabled, osc11) = probe_settings(&app.host);
    if !probe_enabled {
        return false;
    }
    app.late_reprobed = true;
    let env = mare_shared::term_env::var;
    let wl = mare_tui::term_input::query_whitelisted(&env);
    let scheme_owner = osc11 && mare_tui::term_input::multiplexer_owns_color_scheme(&env);
    mare_tui::out::write_own(mare_tui::term_input::probe_query(osc11, wl, scheme_owner));
    true
}

/// Send one nonblocking in-band OSC 11 background query (and `CSI ?996n` when `include_scheme_query`
/// is true inside a color-scheme-owning multiplexer), or read the Windows console color table on
/// legacy conhost, honoring probe and `flavor = "auto"` settings.
/// Replies route through [`apply_inband_escape`] / `apply_inband_reply_bytes` -> `ui/background`.
pub(in crate::app) fn refresh_background_inband(app: &mut App, include_scheme_query: bool) {
    if mare_tui::modes::handed_off() {
        return;
    }
    let (probe_enabled, osc11) = probe_settings(&app.host);
    if !probe_enabled || !osc11 {
        return;
    }
    let mut query = mare_tui::term_input::OSC11_QUERY.to_vec();
    if include_scheme_query && mare_tui::term_input::multiplexer_owns_color_scheme(&mare_shared::term_env::var) {
        query.extend_from_slice(mare_tui::term_input::COLOR_SCHEME_QUERY);
    }
    #[cfg(unix)]
    {
        mare_tui::out::write_own(query);
    }
    #[cfg(windows)]
    {
        if mare_tui::termdetect::detect(&mare_shared::term_env::var) == mare_tui::termdetect::TermKind::LegacyConhost {
            if let Some(rgb) = mare_tui::winprobe::console_background()
                && app.last_win_console_bg != Some(rgb)
            {
                app.last_win_console_bg = Some(rgb);
                let dark = resolve_background_dark(app.probe_state.theme_dark, rgb);
                emit_background(&app.host, dark, rgb);
            }
        } else {
            mare_tui::out::write_own(query);
        }
    }
}

/// Run one periodic Windows appearance poll tick and reschedule if still applicable.
pub(in crate::app) fn poll_windows_appearance(app: &mut App, now: Instant) {
    app.win_appearance_due = None;
    refresh_background_inband(app, false);
    arm_windows_appearance_poll(app, now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mare_tui::termdetect::TermKind;

    #[test]
    fn dec2031_polarity_outranks_osc11_luminance() {
        // Without DEC 2031, luminance decides.
        assert!(resolve_background_dark(None, [30, 30, 30]));
        assert!(!resolve_background_dark(None, [245, 245, 245]));
        // With DEC 2031 Light (false), a dark OSC 11 [30, 30, 30] must not override it.
        assert!(!resolve_background_dark(Some(false), [30, 30, 30]));
        // With DEC 2031 Dark (true), a light OSC 11 [245, 245, 245] must not override it.
        assert!(resolve_background_dark(Some(true), [245, 245, 245]));
    }

    #[test]
    fn windows_appearance_polling_gated_by_platform_dec2031_and_handoff() {
        assert!(should_poll_windows_appearance(true, true, TermKind::WindowsTerminal, true, true, false, false));
        assert!(should_poll_windows_appearance(true, false, TermKind::LegacyConhost, true, true, false, false));
        assert!(!should_poll_windows_appearance(false, true, TermKind::WindowsTerminal, true, true, false, false));
        assert!(!should_poll_windows_appearance(true, true, TermKind::WindowsTerminal, true, true, true, false));
        assert!(!should_poll_windows_appearance(true, true, TermKind::WindowsTerminal, true, false, false, false));
        assert!(!should_poll_windows_appearance(true, true, TermKind::WindowsTerminal, true, true, false, true));
        assert!(!should_poll_windows_appearance(true, false, TermKind::OtherModern, true, true, false, false));
    }
}
