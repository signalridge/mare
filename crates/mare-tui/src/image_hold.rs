//! How long output waits for its pictures before it moves to the scrollback (SPEC §6.5.1).
//!
//! A finished block whose picture is still being prepared stays in the live area (its rows
//! reserved, see [`super::image::render`]): the scrollback can't be redrawn, so a commit then
//! would leave blank rows forever. That wait is bounded: once a block has waited
//! [`wait_limit`] (5 s), it is drawn once more with every picture that still isn't ready as its
//! one-line text placeholder ([`super::image::degrade`]) and committed — as Claude Code degrades
//! an image it can't process to a text placeholder (`CHANGELOG.md:2262`, `:3266`). This also
//! ends the wait of a block with more pictures than the encode cache holds, whose pictures keep
//! evicting each other.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static LIMIT_MS: AtomicU64 = AtomicU64::new(5_000);

/// How long a block waits for its pictures.
pub fn wait_limit() -> Duration {
    Duration::from_millis(LIMIT_MS.load(Ordering::Relaxed))
}

/// Change the wait (tests).
pub fn set_wait_limit(d: Duration) {
    LIMIT_MS.store(d.as_millis() as u64, Ordering::Relaxed);
}

/// The wait of the block at the front of the commit queue.
#[derive(Default)]
pub struct Hold {
    since: Option<(u64, Instant)>,
}

impl Hold {
    /// Draw block `id` with `draw`. `(lines, true)`: they can be committed — every picture is
    /// ready, or the block has waited long enough and was drawn again with text placeholders for
    /// the rest. `(lines, false)`: keep it live (rows reserved) and try again next frame.
    pub fn draw<T>(&mut self, id: u64, now: Instant, mut draw: impl FnMut() -> T) -> (T, bool) {
        let waited = super::image::waited();
        let out = draw();
        if super::image::waited() == waited {
            self.since = None;
            return (out, true);
        }
        let since = match self.since {
            Some((i, s)) if i == id => s,
            _ => {
                self.since = Some((id, now));
                now
            }
        };
        if now.saturating_duration_since(since) < wait_limit() {
            return (out, false);
        }
        self.since = None;
        let _text = super::image::degrade();
        (draw(), true)
    }
}
