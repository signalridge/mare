//! Startup / plugin timing (for `/profile` and `mare --startuptime`, SPEC §3.2.1).

use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static START: OnceLock<Instant> = OnceLock::new();
static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

#[derive(Clone, Debug)]
pub struct Entry {
    /// time since process start
    pub at: Duration,
    /// how long the step took (zero for plain marks)
    pub took: Duration,
    pub label: String,
}

/// Call first thing in `main`.
pub fn start() {
    let _ = START.set(Instant::now());
}

pub fn since_start() -> Duration {
    START.get_or_init(Instant::now).elapsed()
}

/// Record a point in time ("first-frame", "ui/ready").
pub fn mark(label: &str) {
    record(label, Duration::ZERO);
}

/// Record a step with its duration ("plugin:agent", "init.lua").
pub fn record(label: &str, took: Duration) {
    let e = Entry { at: since_start(), took, label: label.to_string() };
    ENTRIES.lock().unwrap().push(e);
}

pub fn entries() -> Vec<Entry> {
    ENTRIES.lock().unwrap().clone()
}

/// Neovim `--startuptime`-style text.
pub fn render() -> String {
    let mut out = String::from("   clock    self  step\n");
    for e in entries() {
        let _ = writeln!(out, "{:8.3} {:7.3}  {}", e.at.as_secs_f64() * 1000.0, e.took.as_secs_f64() * 1000.0, e.label);
    }
    out
}

/// Slow frames (over 16ms), newest last; a fixed ring of [`SLOW_FRAMES`] (jcode
/// `TUI_SLOW_FRAME`). Each entry: ms since start, frame time in ms, what the frame was doing.
pub const SLOW_FRAMES: usize = 128;
static SLOW: Mutex<std::collections::VecDeque<(u64, f64, String)>> = Mutex::new(std::collections::VecDeque::new());

pub fn slow_frame(took: Duration, what: String) {
    let mut q = SLOW.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() == SLOW_FRAMES {
        q.pop_front();
    }
    q.push_back((since_start().as_millis() as u64, took.as_secs_f64() * 1000.0, what));
}

pub fn slow_frames() -> Vec<(u64, f64, String)> {
    SLOW.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

/// Slow Lua callbacks (over 1s), newest last; a fixed ring of [`SLOW_CALLBACKS`].
pub const SLOW_CALLBACKS: usize = 128;

#[derive(Clone, Debug)]
pub struct SlowCallback {
    pub at_ms: u64,
    pub ms: f64,
    pub plugin: String,
    pub event: String,
}

static SLOW_CBS: Mutex<std::collections::VecDeque<SlowCallback>> = Mutex::new(std::collections::VecDeque::new());

pub fn slow_callback(took: Duration, plugin: impl Into<String>, event: impl Into<String>) {
    let mut q = SLOW_CBS.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() == SLOW_CALLBACKS {
        q.pop_front();
    }
    q.push_back(SlowCallback {
        at_ms: since_start().as_millis() as u64,
        ms: took.as_secs_f64() * 1000.0,
        plugin: plugin.into(),
        event: event.into(),
    });
}

pub fn slow_callbacks() -> Vec<SlowCallback> {
    SLOW_CBS.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn slow_frame_ring_keeps_the_newest_128() {
        for i in 0..(super::SLOW_FRAMES + 5) {
            super::slow_frame(std::time::Duration::from_millis(20), format!("f{i}"));
        }
        let v = super::slow_frames();
        assert_eq!(v.len(), super::SLOW_FRAMES);
        assert_eq!(v.last().unwrap().2, format!("f{}", super::SLOW_FRAMES + 4));
    }

    #[test]
    fn slow_callback_ring_keeps_the_newest_128() {
        for i in 0..(super::SLOW_CALLBACKS + 5) {
            super::slow_callback(std::time::Duration::from_millis(1200), format!("p{i}"), format!("e{i}"));
        }
        let v = super::slow_callbacks();
        assert_eq!(v.len(), super::SLOW_CALLBACKS);
        let last = v.last().unwrap();
        assert_eq!(last.plugin, format!("p{}", super::SLOW_CALLBACKS + 4));
        assert_eq!(last.event, format!("e{}", super::SLOW_CALLBACKS + 4));
        assert!((last.ms - 1200.0).abs() < 1.0);
    }
}
