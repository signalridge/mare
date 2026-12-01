/// Current Unix time in milliseconds, or zero if the system clock predates the epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Format an elapsed duration in milliseconds (`42s`, `3m04s`, `1h05m`).
pub fn format_duration_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

thread_local! {
    static CLOCK: std::cell::Cell<fn() -> std::time::Instant> =
        const { std::cell::Cell::new(std::time::Instant::now) };
    static ANIM_T0: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Current monotonic time on this thread's UI/animation clock.
pub fn clock_now() -> std::time::Instant {
    CLOCK.with(|c| (c.get())())
}

/// Override the thread-local UI/animation clock (e.g. `tokio::time::Instant::now` so
/// `tokio::time::pause()` drives `anim_millis()` and UI timers deterministically).
pub fn set_clock(clock: fn() -> std::time::Instant) {
    CLOCK.with(|c| c.set(clock));
    ANIM_T0.with(|t| t.set(Some(clock())));
}

/// Milliseconds on the animation clock (`Node::Frames`, `Node::Spinner`, `Node::Elapsed`).
pub fn anim_millis() -> u64 {
    let now = clock_now();
    let t0 = ANIM_T0.with(|cell| {
        if let Some(t) = cell.get() {
            t
        } else {
            cell.set(Some(now));
            now
        }
    });
    now.saturating_duration_since(t0).as_millis() as u64
}
