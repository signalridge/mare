//! Slow-callback accounting (SPEC §6.7).

/// SPEC §6.7 budget: one Lua callback may keep the loop thread busy for 2ms.
pub const SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_millis(2);

/// Threshold above which a slow Lua callback is also recorded into `/profile` (MK3).
pub const PROFILE_SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_secs(1);

/// SPEC §6.7: a single Lua callback over `slow_threshold` (`slow_callback_ms`, default 2ms) is
/// logged as a warning and aggregated into `/profile`'s callback timing table; callbacks
/// exceeding `profile_threshold` (`slow_callback_record_ms`, default 1s) are also recorded
/// individually into `/profile`. `busy` is the time the callback actually ran on the loop thread
/// (the sum of its polls, see [`timed`]): a listener awaiting a process, a timer or the network
/// isn't slow, it just waits — counting wall time would warn on every such await.
pub(crate) fn slow_callback_with_thresholds(
    event: &str,
    plugin: &str,
    busy: std::time::Duration,
    slow_threshold: std::time::Duration,
    profile_threshold: std::time::Duration,
) {
    if busy > slow_threshold {
        mare_shared::profile::record_callback_timing(busy, plugin, event);
    }
    if busy > profile_threshold {
        tracing::warn!(
            "slow callback: [{plugin}] {event} ran {:.1}ms (exceeded {}ms)",
            busy.as_secs_f64() * 1000.0,
            profile_threshold.as_millis()
        );
        mare_shared::profile::slow_callback(busy, plugin, event);
    } else if busy > slow_threshold {
        tracing::warn!(
            "slow callback: [{plugin}] {event} ran {:.1}ms (budget {}ms)",
            busy.as_secs_f64() * 1000.0,
            slow_threshold.as_millis()
        );
    }
}

fn duration_ms_opt(cfg: &serde_json::Value, key: &str, default: std::time::Duration) -> std::time::Duration {
    match cfg.get(key).and_then(|v| v.as_f64()) {
        Some(ms) if ms.is_finite() && ms >= 0.0 => std::time::Duration::from_secs_f64(ms / 1000.0),
        _ => default,
    }
}

impl crate::Kernel {
    pub(crate) fn callback_thresholds(&self) -> (std::time::Duration, std::time::Duration) {
        let cfg = self.0.config.lock().unwrap_or_else(|e| e.into_inner());
        (
            duration_ms_opt(&cfg, "slow_callback_ms", SLOW_CALLBACK),
            duration_ms_opt(&cfg, "slow_callback_record_ms", PROFILE_SLOW_CALLBACK),
        )
    }

    pub(crate) fn slow_callback_table_rows(&self) -> usize {
        let cfg = self.0.config.lock().unwrap_or_else(|e| e.into_inner());
        match cfg.get("slow_callback_table_rows").and_then(|v| v.as_u64()) {
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
            None => mare_shared::profile::DEFAULT_CALLBACK_TIMING_ROWS,
        }
    }

    pub(crate) fn record_slow_callback(&self, event: &str, plugin: &str, busy: std::time::Duration) {
        let (slow_threshold, profile_threshold) = self.callback_thresholds();
        slow_callback_with_thresholds(event, plugin, busy, slow_threshold, profile_threshold);
    }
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
        // A wide separation tolerates a descheduled poll while still rejecting wall-clock timing.
        let (_, waited) = timed(tokio::time::sleep(std::time::Duration::from_secs(1))).await;
        assert!(waited < std::time::Duration::from_millis(750), "an await is not busy time: {waited:?}");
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
        slow_callback_with_thresholds(
            under_event,
            "timing-plugin",
            std::time::Duration::from_millis(999),
            SLOW_CALLBACK,
            PROFILE_SLOW_CALLBACK,
        );
        slow_callback_with_thresholds(
            over_event,
            "timing-plugin",
            std::time::Duration::from_millis(1250),
            SLOW_CALLBACK,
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

    #[test]
    fn slow_callback_respects_custom_thresholds_for_aggregation_and_recording() {
        let plugin = "timing-custom-plugin";
        let slow_thresh = std::time::Duration::from_millis(10);
        let record_thresh = std::time::Duration::from_millis(50);

        // 5ms <= 10ms: neither aggregated nor recorded
        slow_callback_with_thresholds(
            "custom/under_slow",
            plugin,
            std::time::Duration::from_millis(5),
            slow_thresh,
            record_thresh,
        );
        // 25ms > 10ms, <= 50ms: aggregated, not individually recorded
        slow_callback_with_thresholds(
            "custom/over_slow",
            plugin,
            std::time::Duration::from_millis(25),
            slow_thresh,
            record_thresh,
        );
        // 75ms > 50ms: both aggregated and individually recorded
        slow_callback_with_thresholds(
            "custom/over_record",
            plugin,
            std::time::Duration::from_millis(75),
            slow_thresh,
            record_thresh,
        );

        let timings: Vec<_> =
            mare_shared::profile::callback_timings(100).into_iter().filter(|t| t.plugin == plugin).collect();
        assert_eq!(timings.len(), 2);
        assert_eq!(timings[0].event, "custom/over_record");
        assert_eq!(timings[1].event, "custom/over_slow");

        let recorded = mare_shared::profile::slow_callbacks();
        assert!(!recorded.iter().any(|c| c.plugin == plugin && c.event == "custom/over_slow"));
        assert!(recorded.iter().any(|c| c.plugin == plugin && c.event == "custom/over_record"));
    }

    #[test]
    fn kernel_reads_callback_thresholds_and_table_rows_from_config() {
        let lua = mlua::Lua::new();
        let k = crate::Kernel::new(lua, serde_json::json!({})).unwrap();
        assert_eq!(k.callback_thresholds(), (SLOW_CALLBACK, PROFILE_SLOW_CALLBACK));
        assert_eq!(k.slow_callback_table_rows(), mare_shared::profile::DEFAULT_CALLBACK_TIMING_ROWS);

        k.set_config(serde_json::json!({
            "slow_callback_ms": 5,
            "slow_callback_record_ms": 250,
            "slow_callback_table_rows": 42
        }));
        assert_eq!(
            k.callback_thresholds(),
            (std::time::Duration::from_millis(5), std::time::Duration::from_millis(250))
        );
        assert_eq!(k.slow_callback_table_rows(), 42);
    }
}
