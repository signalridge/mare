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
