//! Terminal capabilities: the startup probe, the caps table, `ui/caps`.

use crate::app::*;

/// The shared terminal response budget.
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

// The write queue has its own bound; it is not part of the terminal response budget.
#[cfg(unix)]
const PROBE_FLUSH_TIMEOUT: Duration = Duration::from_millis(100);

/// Serializes `ui/caps` waterfall runs so listeners handle one update at a time in order,
/// newer updates supersede in-flight results, and piled-up updates coalesce to the newest.
#[derive(Default)]
pub(in crate::app) struct CapsQueue {
    /// Incremented for every published update; only a matching result may be applied.
    seq: u64,
    running: bool,
    /// The newest update waiting for the current waterfall to finish.
    pending: Option<(u64, serde_json::Value)>,
}

impl App {
    /// Terminal capabilities: static table + probe answers + the user's `terminal_caps` entries,
    /// stored for `mare.ui.caps()` and passed through the `ui/caps` waterfall.
    pub(in crate::app) fn publish_caps(&mut self, probe: &mare_tui::term_input::Probe) {
        let env = |k: &str| std::env::var(k).ok();
        let mux = mare_shared::ansi::detect_multiplexer_name(env).unwrap_or("");
        let cfg = self.host.kernel.config();
        let term_color_opt = cfg.pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
        let icons_opt = cfg.get("icons").and_then(|v| v.as_str()).map(str::to_string);
        let color_mode = mare_shared::style::ColorMode::resolve(term_color_opt.as_deref(), &env, probe.truecolor);
        let detected_emoji_wide = mare_tui::termcaps::detect(&env).is_none_or(|c| c.emoji_wide);
        let resolved_icons = mare_shared::style::resolve_icons(icons_opt.as_deref(), &env, Some(detected_emoji_wide));
        let mut caps = serde_json::json!({
            "alternate_screen": self.is_fullscreen(),
            "sync": self.renderer.caps.sync,
            "scroll_region": self.renderer.caps.scroll_region,
            "position_known": self.renderer.scroll_insert_ready(),
            "color_depth": color_mode.as_str(),
            "truecolor": color_mode == ColorMode::TrueColor,
            "no_color": color_mode == ColorMode::NoColor,
            "icons": resolved_icons,
            "grapheme": probe.grapheme.unwrap_or(false),
            "kitty_keyboard": probe.kitty.is_some(),
            "probed": probe.cursor_row.is_some() || probe.sync.is_some(),
            "probed_truecolor": probe.truecolor,
            "term": env("TERM").unwrap_or_default(),
            "term_program": env("TERM_PROGRAM").unwrap_or_default(),
            "multiplexer": mux,
            // the static capability table: Terminal.app before macOS Tahoe
            // draws many emoji one cell wide (the ui plugin picks ASCII icons there)
            "emoji_wide": detected_emoji_wide,
            "terminal": mare_tui::termcaps::detect(&env).map(|c| c.name).unwrap_or(""),
            // the width rule: MARE_WIDTH_METHOD, then the mode 2027 answer, then
            // the table — "unicode" (grapheme clusters) or "wcwidth" (code point by code point)
            "width_method": mare_tui::termcaps::width_method(&env, probe.grapheme_set).name(),
            // capabilities: image protocol, OSC 8 links, cell size, what the probe heard
            "images": image_protocol(&cfg, &env, Some(probe)).name(),
            "hyperlinks": hyperlinks(&env, probe.xtversion.as_deref()),
            "xtversion": probe.xtversion.clone().unwrap_or_default(),
            "da1": probe.da1.clone(),
            "cell_px": probe.cell_px.map(|(w, h)| serde_json::json!([w, h])).unwrap_or(serde_json::Value::Null),
        });
        if let Some(b) = self.a11y.screen_reader {
            caps["screen_reader"] = serde_json::json!(b);
        }
        if let Some(b) = self.a11y.prefers_reduced_motion {
            caps["prefers_reduced_motion"] = serde_json::json!(b);
        }
        // `terminal_caps = { { match = { TERM_PROGRAM = "…" }, caps = { sync = false } }, … }`
        if let Some(entries) = self.host.kernel.config().get("terminal_caps").and_then(|v| v.as_array().cloned()) {
            for e in entries {
                let matches = e.get("match").and_then(|m| m.as_object()).is_none_or(|m| {
                    m.iter().all(|(k, v)| env(k).is_some_and(|have| v.as_str().is_some_and(|want| have.contains(want))))
                });
                if let (true, Some(over)) = (matches, e.get("caps").and_then(|c| c.as_object())) {
                    for (k, v) in over {
                        caps[k] = v.clone();
                    }
                }
            }
        }
        self.apply_caps(caps.clone());
        self.caps_queue.seq = self.caps_queue.seq.wrapping_add(1);
        self.caps_published = true;
        if self.host.kernel.listener_count("ui/caps") > 0 {
            let seq = self.caps_queue.seq;
            if self.caps_queue.running {
                self.caps_queue.pending = Some((seq, caps));
            } else {
                self.spawn_caps_waterfall(seq, caps);
            }
        } else {
            self.caps_queue.pending = None;
        }
    }

    fn spawn_caps_waterfall(&mut self, seq: u64, caps: serde_json::Value) {
        self.caps_queue.running = true;
        let (h, tx) = (self.host.clone(), self.app_tx.clone());
        tokio::task::spawn_local(async move {
            let lua = h.lua();
            let result = match mare_shared::lua::json_to_lua(lua, &caps) {
                Ok(v) => {
                    let out = h.kernel.waterfall("ui/caps", v, mlua::MultiValue::new()).await;
                    mare_shared::lua::lua_to_json(lua, out).ok().filter(serde_json::Value::is_object)
                }
                Err(_) => None,
            };
            // Always send even on conversion or listener failure so the next pending update runs.
            let _ = tx.send(AppMsg::Caps(seq, result));
        });
    }

    pub(in crate::app) fn handle_caps_result(&mut self, seq: u64, caps: Option<serde_json::Value>) {
        self.caps_queue.running = false;
        if seq == self.caps_queue.seq
            && let Some(caps) = caps
        {
            self.apply_caps(caps);
        }
        if !self.caps_queue.running
            && let Some((next_seq, next_caps)) = self.caps_queue.pending.take()
            && self.host.kernel.listener_count("ui/caps") > 0
        {
            self.spawn_caps_waterfall(next_seq, next_caps);
        }
    }

    pub(in crate::app) fn apply_caps(&mut self, mut caps: serde_json::Value) {
        let env = |k: &str| std::env::var(k).ok();
        let cfg = self.host.kernel.config();
        let term_color_opt = cfg.pointer("/terminal/color").and_then(|v| v.as_str()).map(str::to_string);
        let icons_opt = cfg.get("icons").and_then(|v| v.as_str()).map(str::to_string);

        if let Some(b) = caps.get("sync").and_then(|v| v.as_bool()) {
            self.renderer.caps.sync = b;
        }
        if let Some(b) = caps.get("scroll_region").and_then(|v| v.as_bool()) {
            self.renderer.caps.scroll_region = b;
        }
        let explicit_opt = term_color_opt.as_deref().and_then(ColorMode::parse);
        let cap_probed_tc = caps.get("probed_truecolor").and_then(|v| v.as_bool());
        let base_color = ColorMode::resolve(term_color_opt.as_deref(), &env, cap_probed_tc);
        let resolved_color = if let Some(m) = explicit_opt {
            m
        } else if mare_shared::style::no_color_env(&env) {
            ColorMode::NoColor
        } else {
            let cd = caps.get("color_depth").and_then(|v| v.as_str()).and_then(ColorMode::parse);
            let tc = caps.get("truecolor").and_then(|v| v.as_bool());
            if cd.is_some_and(|m| m != base_color) {
                cd.unwrap()
            } else if tc == Some(false) && base_color == ColorMode::TrueColor {
                ColorMode::Ansi256
            } else if tc == Some(true) && base_color != ColorMode::TrueColor {
                ColorMode::TrueColor
            } else {
                cd.unwrap_or(base_color)
            }
        };
        self.renderer.color = resolved_color;
        if self.ui.theme.read().unwrap().color_mode != resolved_color {
            self.ui.theme.write().unwrap().color_mode = resolved_color;
            mare_shared::style::theme_changed();
        }
        caps["color_depth"] = serde_json::json!(resolved_color.as_str());
        caps["truecolor"] = serde_json::json!(resolved_color == ColorMode::TrueColor);
        caps["no_color"] = serde_json::json!(resolved_color == ColorMode::NoColor);
        if resolved_color != base_color && explicit_opt.is_none() && !mare_shared::style::no_color_env(&env) {
            caps["color_depth_override"] = serde_json::json!(resolved_color.as_str());
        } else if let Some(obj) = caps.as_object_mut() {
            obj.remove("color_depth_override");
        }

        let emoji_wide = caps.get("emoji_wide").and_then(|v| v.as_bool());
        caps["icons"] = serde_json::json!(mare_shared::style::resolve_icons(icons_opt.as_deref(), &env, emoji_wide));
        if let Some(m) =
            caps.get("width_method").and_then(|v| v.as_str()).and_then(mare_shared::style::WidthMethod::parse)
        {
            mare_shared::style::set_width_method(m);
        }
        if let Some(p) = caps.get("images").and_then(|v| v.as_str()).and_then(mare_tui::image::Protocol::parse) {
            mare_tui::image::set_protocol(p);
        }
        if let Some([w, h]) = caps
            .get("cell_px")
            .and_then(|v| v.as_array())
            .map(|a| [a.first().and_then(|v| v.as_u64()).unwrap_or(0), a.get(1).and_then(|v| v.as_u64()).unwrap_or(0)])
        {
            if w > 0 && h > 0 {
                self.probe_state.cell_px = Some((w as u32, h as u32));
            }
            mare_tui::image::set_cell_px(w as u32, h as u32);
        }
        if let Some(b) = caps.get("hyperlinks").and_then(|v| v.as_bool())
            && self.ui.theme.read().unwrap().md.osc8 != b
        {
            self.ui.theme.write().unwrap().md.osc8 = b;
            mare_shared::style::theme_changed();
        }
        *self.ui.caps.write().unwrap() = caps.clone();
        self.emit("ui/caps-changed", caps);
    }
}

/// Read the startup probe's replies (the query itself went out through the write exit, in
/// order with the frames). Waits for the DA1 fence with a hard deadline (`select(2)`, which works
/// on macOS ttys). Runs once, before the event reader starts.
#[cfg(unix)]
pub(in crate::app) fn read_probe() -> ProbeReply {
    // Give the queued query a bounded flush window before starting the response deadline.
    mare_tui::out::wait_idle(PROBE_FLUSH_TIMEOUT);
    read_probe_from_fd(0)
}

#[cfg(unix)]
fn read_probe_from_fd(fd: libc::c_int) -> ProbeReply {
    read_probe_with(
        |left| {
            let ready = unsafe {
                let mut set: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&mut set);
                libc::FD_SET(fd, &mut set);
                let mut tv = libc::timeval { tv_sec: 0, tv_usec: left.as_micros().min(999_999) as _ };
                libc::select(fd + 1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv)
            };
            if ready < 0 { Err(std::io::Error::last_os_error()) } else { Ok(ready > 0) }
        },
        |chunk| {
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
        },
    )
}

#[cfg(unix)]
fn read_probe_with(
    mut select: impl FnMut(Duration) -> std::io::Result<bool>,
    mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> ProbeReply {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut buf: Vec<u8> = Vec::with_capacity(128);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match select(left) {
            Ok(true) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        }
        let mut chunk = [0u8; 512];
        let n = match read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        // the DA1 reply (`ESC [ ? … c`) comes last: stop as soon as it arrived
        if mare_tui::term_input::probe_complete(&buf) {
            break;
        }
    }
    let rgb = parse_osc11(&String::from_utf8_lossy(&buf));
    let (typed, tail) = mare_tui::term_input::strip_replies_with_tail(&buf);
    (rgb, mare_tui::term_input::parse_probe(&buf), typed, tail)
}

#[cfg(not(unix))]
pub(in crate::app) fn read_probe() -> ProbeReply {
    (None, Default::default(), vec![], vec![])
}

/// Probe result: background RGB (OSC 11), the capability answers, keys typed meanwhile, and any
/// unfinished escape tail to hand off to the live input decoder.
pub(in crate::app) type ProbeReply = (Option<[u8; 3]>, mare_tui::term_input::Probe, Vec<u8>, Vec<u8>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Osc8Support {
    Supported,
    Unsupported,
    Unknown,
}

fn classify_xtversion_osc8(xtversion: &str) -> Osc8Support {
    let xl = xtversion.trim().to_ascii_lowercase();
    if xl.is_empty() {
        return Osc8Support::Unknown;
    }
    if ["libvterm", "apple_terminal", "jediterm"].iter().any(|k| xl.contains(k)) {
        return Osc8Support::Unsupported;
    }
    if ["kitty", "ghostty", "wezterm", "iterm2", "warp", "alacritty", "mintty", "foot", "contour", "vscode", "zed"]
        .iter()
        .any(|k| xl.contains(k))
    {
        return Osc8Support::Supported;
    }
    Osc8Support::Unknown
}

/// OSC 8 hyperlinks: reconcile active `XTVERSION` / `TERM` against `TERM_PROGRAM` and inherited
/// markers so live identity probes (`Alacritty`, `kitty`, `libvterm`, etc.) and specific active
/// `TERM` values override stale `TERM_PROGRAM` / `TERMINAL_EMULATOR` / outer markers, while
/// multiplexers and non-graphics `TERM` disable OSC 8.
pub(in crate::app) fn hyperlinks(var: &dyn Fn(&str) -> Option<String>, xtversion: Option<&str>) -> bool {
    if mare_shared::ansi::is_tmux_env(var) || mare_shared::ansi::is_screen_env(var) {
        return false;
    }
    let non_empty = |k: &str| var(k).filter(|v| !v.is_empty());
    let lower = |k: &str| non_empty(k).unwrap_or_default().to_ascii_lowercase();
    let (prog, term) = (lower("TERM_PROGRAM"), lower("TERM"));
    if term == "linux" || term == "dumb" {
        return false;
    }
    if let Some(xt) = xtversion {
        match classify_xtversion_osc8(xt) {
            Osc8Support::Supported => return true,
            Osc8Support::Unsupported => return false,
            Osc8Support::Unknown => {}
        }
    }
    if term.contains("kitty") || term.contains("ghostty") || term == "alacritty" || term.starts_with("alacritty-") {
        return true;
    }
    if lower("TERMINAL_EMULATOR") == "jetbrains-jediterm" {
        return false;
    }
    if !prog.is_empty() {
        return ["kitty", "ghostty", "wezterm", "warpterminal", "iterm.app", "alacritty", "vscode", "zed"]
            .contains(&prog.as_str());
    }
    non_empty("KITTY_WINDOW_ID").is_some()
        || non_empty("WEZTERM_PANE").is_some()
        || non_empty("GHOSTTY_RESOURCES_DIR").is_some()
        || non_empty("ITERM_SESSION_ID").is_some()
        || non_empty("WT_SESSION").is_some()
        || non_empty("ALACRITTY_WINDOW_ID").is_some()
}

/// OSC 8 hyperlinks by environment alone (delegates to [`hyperlinks`] without probe data).
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::app) fn hyperlinks_by_env(var: &dyn Fn(&str) -> Option<String>) -> bool {
    hyperlinks(var, None)
}

/// Image protocol: `images_protocol` wins, else environment then probe.
pub(in crate::app) fn image_protocol(
    config: &serde_json::Value,
    var: &dyn Fn(&str) -> Option<String>,
    probe: Option<&mare_tui::term_input::Probe>,
) -> mare_tui::image::Protocol {
    use mare_tui::image::{Protocol, detect};
    if let Some(p) = config.get("images_protocol").and_then(|v| v.as_str()).and_then(Protocol::parse) {
        return p;
    }
    match probe {
        Some(p) => detect(var, p.xtversion.as_deref(), &p.da1),
        None => mare_tui::image::detect_env(var).unwrap_or(Protocol::None),
    }
}

/// Whether the active terminal is iTerm2 (by environment, XTVERSION probe, or explicit config).
pub(in crate::app) fn is_iterm2_terminal(
    config: &serde_json::Value,
    var: &dyn Fn(&str) -> Option<String>,
    probe: &mare_tui::term_input::Probe,
) -> bool {
    use mare_tui::image::{Protocol, detect};
    detect(var, probe.xtversion.as_deref(), &probe.da1) == Protocol::Iterm2
        || image_protocol(config, var, Some(probe)) == Protocol::Iterm2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_timeout_is_bounded() {
        assert_eq!(PROBE_TIMEOUT, Duration::from_millis(250));
    }

    #[cfg(unix)]
    #[test]
    fn probe_reads_replies_and_replays_typed_bytes_at_the_fence() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(b"h\x1b]11;rgb:1c1c/1c1c/1c1c\x1b\\i\x1b[12;1R\x1b[?62;22c").unwrap();
        let (rgb, probe, typed, tail) = read_probe_from_fd(reader.as_raw_fd());
        assert_eq!(rgb, Some([28, 28, 28]));
        assert_eq!(probe.cursor_row, Some(12));
        assert_eq!(probe.da1, vec![62, 22]);
        assert_eq!(typed, b"hi");
        assert!(tail.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn probe_retries_interrupted_select_and_read_preserving_partial_reply() {
        let mut selects = 0;
        let mut reads = 0;
        let (rgb, probe, typed, tail) = read_probe_with(
            |_| {
                selects += 1;
                if selects == 2 { Err(std::io::ErrorKind::Interrupted.into()) } else { Ok(true) }
            },
            |buf| {
                reads += 1;
                let part: &[u8] = match reads {
                    1 => b"h\x1b]11;rgb:1c1c/",
                    2 => return Err(std::io::ErrorKind::Interrupted.into()),
                    _ => b"1c1c/1c1c\x1b\\i\x1b[12;1R\x1b[?62;22c",
                };
                buf[..part.len()].copy_from_slice(part);
                Ok(part.len())
            },
        );
        assert_eq!(rgb, Some([28, 28, 28]));
        assert_eq!(probe.da1, vec![62, 22]);
        assert_eq!(typed, b"hi");
        assert!(tail.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn probe_stops_cleanly_on_select_timeout_or_read_eof_and_image_protocol_respects_config() {
        let (rgb, probe, typed, tail) = read_probe_with(|_| Ok(false), |_| unreachable!("read should not run"));
        assert_eq!((rgb, probe.da1.len(), typed.len(), tail.len()), (None, 0, 0, 0));

        let (rgb2, probe2, typed2, tail2) = read_probe_with(|_| Ok(true), |_| Ok(0));
        assert_eq!((rgb2, probe2.da1.len(), typed2.len(), tail2.len()), (None, 0, 0, 0));

        let (rgb3, probe3, typed3, tail3) =
            read_probe_with(|_| Ok(true), |_| Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)));
        assert_eq!((rgb3, probe3.da1.len(), typed3.len(), tail3.len()), (None, 0, 0, 0));

        let proto = image_protocol(&serde_json::json!({ "images_protocol": "kitty" }), &|_| None, None);
        assert_eq!(proto, mare_tui::image::Protocol::Kitty);
    }

    #[test]
    fn multiplexer_and_hyperlink_detection_handles_empty_and_tmux_screen_markers() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|&&(pk, _)| pk == k).map(|&(_, v)| v.to_string())
        };
        assert!(hyperlinks_by_env(&env(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "")])));
        assert!(!hyperlinks_by_env(&env(&[("TERM_PROGRAM", "ghostty"), ("TMUX_PANE", "%0")])));
        assert!(!hyperlinks_by_env(&env(&[
            ("TERM_PROGRAM", "ghostty"),
            ("STY", "123.pts-0"),
            ("TERM", "xterm-256color"),
        ])));
        assert!(!hyperlinks_by_env(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("KITTY_WINDOW_ID", "1")])));
        assert!(hyperlinks_by_env(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-kitty")])));
        assert!(hyperlinks_by_env(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-ghostty")])));
        assert!(!hyperlinks_by_env(&env(&[("TERM_PROGRAM", "kitty"), ("TERM", "linux")])));
        assert!(hyperlinks(
            &env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")]),
            Some("kitty(0.35.0)")
        ));
        assert!(hyperlinks(
            &env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")]),
            Some("Alacritty 0.13.2")
        ));
        assert!(hyperlinks(
            &env(&[("TERMINAL_EMULATOR", "jetbrains-jediterm"), ("TERM", "xterm-256color")]),
            Some("kitty(0.35.0)")
        ));
        assert!(!hyperlinks(&env(&[("KITTY_WINDOW_ID", "1")]), Some("libvterm 0.3.3")));
    }
}
