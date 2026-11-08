//! Frame scheduling (SPEC §6.4.1 / §6.7; OpenTUI `renderer.ts`, jcode `redraw_schedule.rs`).
//!
//! - at most 60 frames a second; input renders immediately (no frame-interval wait);
//! - while the previous frame is still being written, the next one waits for the writer to
//!   drain (backpressure) instead of piling up;
//! - the *timed* redraw (spinner / countdown animation) slows down when nothing happens:
//!   every 80ms while streaming, 250ms otherwise, 5s after 30s without input or output and
//!   whenever the terminal is unfocused. Only the timer slows — any state change (input,
//!   output, a job ending, a notification) still redraws at once, so what is shown is the same
//!   as without the slowdown.
//!
//! Pure: every decision takes `now`, so tests drive it with a synthetic clock.

use std::time::{Duration, Instant};

pub const FRAME: Duration = Duration::from_millis(16);
pub const ANIMATE: Duration = Duration::from_millis(80);
pub const IDLE: Duration = Duration::from_millis(250);
pub const DEEP_IDLE: Duration = Duration::from_secs(5);
pub const DEEP_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct Schedule {
    last_draw: Option<Instant>,
    last_activity: Instant,
    focused: bool,
}

impl Schedule {
    pub fn new(now: Instant) -> Self {
        Self { last_draw: None, last_activity: now, focused: true }
    }

    /// Input or output happened (keys, UI commands, streamed text).
    pub fn activity(&mut self, now: Instant) {
        self.last_activity = now;
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn drawn(&mut self, now: Instant) {
        self.last_draw = Some(now);
    }

    pub fn idle_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last_activity)
    }

    /// May a frame be drawn now? `urgent` (input) skips the 60 fps limit; a busy writer
    /// (`writer_busy`) defers everything until it drains.
    pub fn can_draw(&self, now: Instant, urgent: bool, writer_busy: bool) -> bool {
        if writer_busy {
            return false;
        }
        urgent || self.last_draw.is_none_or(|t| now.saturating_duration_since(t) >= FRAME)
    }

    /// How long until a pending (dirty) frame may be drawn.
    pub fn frame_delay(&self, now: Instant) -> Duration {
        self.last_draw.map_or(Duration::ZERO, |t| FRAME.saturating_sub(now.saturating_duration_since(t)))
    }

    /// Interval of the timed redraw while something on screen animates.
    pub fn animation_interval(&self, now: Instant, streaming: bool) -> Duration {
        if !self.focused || self.idle_for(now) >= DEEP_AFTER {
            DEEP_IDLE
        } else if streaming {
            ANIMATE
        } else {
            IDLE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_redraw_slows_with_idleness_and_focus() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        assert_eq!(s.animation_interval(t0, true), ANIMATE);
        assert_eq!(s.animation_interval(t0, false), IDLE);
        assert_eq!(s.animation_interval(t0 + Duration::from_secs(31), true), DEEP_IDLE);
        s.activity(t0 + Duration::from_secs(31));
        assert_eq!(s.animation_interval(t0 + Duration::from_secs(32), true), ANIMATE, "activity wakes it");
        s.set_focused(false);
        assert_eq!(s.animation_interval(t0 + Duration::from_secs(32), true), DEEP_IDLE);
    }

    #[test]
    fn input_skips_the_frame_limit_but_never_a_busy_writer() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        assert!(s.can_draw(t0, false, false));
        s.drawn(t0);
        let soon = t0 + Duration::from_millis(5);
        assert!(!s.can_draw(soon, false, false));
        assert!(s.can_draw(soon, true, false), "input renders immediately");
        assert!(!s.can_draw(soon, true, true), "backpressure wins");
        assert_eq!(s.frame_delay(soon), Duration::from_millis(11));
        assert!(s.can_draw(t0 + FRAME, false, false));
    }
}
