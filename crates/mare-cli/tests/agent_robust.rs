//! Agent robustness: transient errors are retried; a context overflow triggers one compaction
//! and the request is retried (pi/dsh/Codex behaviour).

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[tokio::test]
async fn retry_and_overflow_recovery() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let script = serde_json::json!([
        { "error": "overloaded", "retryable": true },
        { "text": "looking", "tool_calls": [{ "name": "ls", "arguments": {} }] },
        { "error": "prompt is too long", "kind": "context_overflow" },
        { "text": "## Original Request\nlook around" },
        { "text": "after compaction" }
    ]);
    let host = Host::new(HostOptions {
        cwd: std::fs::canonicalize(work.path()).unwrap(),
        mode: Mode::Print,
        config: serde_json::json!({
            "model": "faux/echo",
            "plugins": {
                "provider-faux": { "script": script },
                "llm": { "retry_base_ms": 5 },
                "compact": { "keep_recent_tokens": 1 },
            }
        }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    let res = host.prompt("look", serde_json::json!({})).await.unwrap();
    assert_eq!(res["error"], serde_json::Value::Null, "{res}");
    assert_eq!(res["text"], "after compaction");
    // the overflowed request is not part of history; the context now starts with the summary
    let state = host.state().await;
    assert!(state["message_count"].as_i64().unwrap() >= 2, "{state}");
    host.shutdown().await;
}
