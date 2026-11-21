//! Compaction (SPEC §5.5.1; pi incremental summary, dsh prune-then-remeasure and threshold,
//! Codex compact / compact_remote / history protocol units, Kimi overflow limit): staged,
//! re-measured after each stage, a summary replaces only when it succeeded, originals stay in the
//! log, dropped messages are recorded and said.

use crate::common::*;
use serde_json::json;

mod cancellation;
mod images;
mod model_switch;
mod prepared_request;
mod remote;
mod stages;
mod summary;
mod usage_resume;

/// Record every summary request (llm:complete) as JSON in the global SENT (a list).
const RECORD_REQUESTS: &str = r#"local orig = L.complete
    SENT = {}
    L.complete = function(self, req) SENT[#SENT + 1] = mare.json.encode(req.messages) return orig(self, req) end"#;

/// A long synthetic history: `n` user/assistant pairs of ~200 words each, tagged OLD-<i>.
fn long_history(n: usize) -> String {
    format!(
        r#"local msgs = {{}}
        for i = 1, {n} do
            msgs[#msgs + 1] = {{ role = "user", content = {{ {{ type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) }} }} }}
            msgs[#msgs + 1] = {{ role = "assistant", content = {{ {{ type = "text", text = "ack" }} }} }}
        end
        A:set_messages(msgs)"#
    )
}
