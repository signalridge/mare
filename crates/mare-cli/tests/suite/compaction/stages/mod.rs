//! The compaction stages: automatic and manual runs, order, limits and what a failed run leaves.

use super::*;

/// What every request carries besides the messages (system prompt + tool declarations): the
/// compaction estimate counts it (Codex history.rs), so token thresholds in tests sit above it.
pub(super) async fn overhead(env: &TestEnv) -> i64 {
    let h = env.host().faux(json!([])).no_session().build().await;
    global(&h, "K", h.service_table("compact").unwrap());
    let o: i64 = eval(&h, "return K:measure()").await;
    h.shutdown().await;
    o
}

mod admission;
mod recovery;
mod retention;
