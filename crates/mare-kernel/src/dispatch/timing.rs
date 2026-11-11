//! Slow-callback accounting (SPEC §6.7).

/// SPEC §6.7 budget: one Lua callback may keep the loop thread busy for 2ms.
pub const SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_millis(2);

/// SPEC §6.7: a single Lua callback over [`SLOW_CALLBACK`] is logged as a warning. `busy` is the
/// time the callback actually ran on the loop thread (the sum of its polls, see [`timed`]): a
/// listener awaiting a process, a timer or the network isn't slow, it just waits — counting wall
/// time would warn on every such await.
pub(crate) fn slow_callback(event: &str, plugin: &str, busy: std::time::Duration) {
    if busy > SLOW_CALLBACK {
        tracing::warn!("slow callback: [{plugin}] {event} ran {:.1}ms (budget 2ms)", busy.as_secs_f64() * 1000.0);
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
        let (_, waited) = timed(tokio::time::sleep(std::time::Duration::from_millis(30))).await;
        assert!(waited < SLOW_CALLBACK, "an await is not busy time: {waited:?}");
        let (_, spun) = timed(async {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_millis(5) {}
        })
        .await;
        assert!(spun >= std::time::Duration::from_millis(5), "{spun:?}");
    }
}
