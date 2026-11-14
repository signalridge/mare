//! Slow-callback accounting (SPEC §6.7).

/// SPEC §6.7 budget: one Lua callback may keep the loop thread busy for 2ms.
pub const SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_millis(2);

/// Threshold above which a slow Lua callback is also recorded into `/profile` (MK3).
pub const PROFILE_SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_secs(1);

/// SPEC §6.7: a single Lua callback over [`SLOW_CALLBACK`] is logged as a warning, and callbacks
/// exceeding `profile_threshold` (1s in production) are also recorded into `/profile`. `busy` is
/// the time the callback actually ran on the loop thread (the sum of its polls, see [`timed`]): a
/// listener awaiting a process, a timer or the network isn't slow, it just waits — counting wall
/// time would warn on every such await.
pub(crate) fn slow_callback_with_threshold(
    event: &str,
    plugin: &str,
    busy: std::time::Duration,
    profile_threshold: std::time::Duration,
) {
    if busy > profile_threshold {
        tracing::warn!(
            "slow callback: [{plugin}] {event} ran {:.1}ms (exceeded {}ms)",
            busy.as_secs_f64() * 1000.0,
            profile_threshold.as_millis()
        );
        mare_shared::profile::slow_callback(busy, plugin, event);
    } else if busy > SLOW_CALLBACK {
        tracing::warn!("slow callback: [{plugin}] {event} ran {:.1}ms (budget 2ms)", busy.as_secs_f64() * 1000.0);
    }
}

pub(crate) fn slow_callback(event: &str, plugin: &str, busy: std::time::Duration) {
    slow_callback_with_threshold(event, plugin, busy, PROFILE_SLOW_CALLBACK);
}

/// Run `fut` and measure the time spent inside its polls (CPU time on the loop thread, awaits
/// excluded).
pub async fn timed<F: std::future::Future>(fut: F) -> (F::Output, std::time::Duration) {
    let mut fut = std::pin::pin!(fut);
    let mut busy = std::time::Duration::ZERO;
    let out = std::future::poll_fn(|cx| {
        let t0 = std::time::Instant::now();
        let r = fut.as_mut().poll(cx);
        busy += t0.elapsed();
        r
    })
    .await;
    (out, busy)
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    /// SPEC §6.7: the slow-callback budget counts the time a callback runs, not the time it waits.
    #[tokio::test]
    async fn timed_counts_polls_not_awaits() {
        let (_, waited) = timed(tokio::time::sleep(std::time::Duration::from_millis(30))).await;
        assert!(waited < SLOW_CALLBACK, "an await is not busy time: {waited:?}");
        let (_, spun) = timed(async {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_millis(5) {}
        })
        .await;
        assert!(spun >= std::time::Duration::from_millis(5), "{spun:?}");
    }

    #[test]
    fn slow_callback_over_1s_is_recorded_in_profile_without_sleep() {
        let under_event = "timing_test/under_threshold";
        let over_event = "timing_test/over_threshold";
        slow_callback_with_threshold(
            under_event,
            "timing-plugin",
            std::time::Duration::from_millis(999),
            PROFILE_SLOW_CALLBACK,
        );
        slow_callback_with_threshold(
            over_event,
            "timing-plugin",
            std::time::Duration::from_millis(1250),
            PROFILE_SLOW_CALLBACK,
        );
        let recorded = mare_shared::profile::slow_callbacks();
        assert!(!recorded.iter().any(|c| c.event == under_event));
        let hit = recorded
            .iter()
            .find(|c| c.event == over_event && c.plugin == "timing-plugin")
            .expect("callback > 1s should be recorded in profile");
        assert!((hit.ms - 1250.0).abs() < 1.0, "unexpected ms: {}", hit.ms);
    }
}
