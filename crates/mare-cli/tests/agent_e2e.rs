//! End-to-end agent loop with the scripted `faux` provider: tool call → real tool execution →
//! final answer, persisted to a session that resumes with the same context.

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[tokio::test]
async fn faux_loop_edits_file_and_persists_session() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(faux_loop_edits_file_and_persists_session_inner()).await
}

async fn faux_loop_edits_file_and_persists_session_inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    std::fs::write(cwd.join("hello.txt"), "hello\nworld\n").unwrap();
    // turn 1: read; turn 2: hashline edit using the anchor of line 2; turn 3: answer
    let world = mare_edit::hashline::line_hash("world");
    let script = serde_json::json!([
        { "text": "Reading.", "tool_calls": [{ "name": "read", "arguments": { "path": "hello.txt" } }] },
        { "tool_calls": [{ "name": "edit", "arguments": { "path": "hello.txt",
            "edits": [{ "op": "replace", "start": format!("2:{world}"), "lines": ["mare"] }] } }] },
        { "text": "Changed world to mare." }
    ]);
    let config = serde_json::json!({
        "model": "faux/echo",
        "plugins": { "provider-faux": { "script": script } },
    });

    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let opts = |args: serde_json::Value| HostOptions {
        cwd: cwd.clone(),
        mode: Mode::Print,
        config: config.clone(),
        load_init: false,
        project_trusted: false,
        args,
        no_user_plugins: true,
    };
    let host = Host::new(opts(serde_json::json!({}))).await.unwrap();
    let res = host.prompt("rename world", serde_json::json!({})).await.unwrap();
    assert_eq!(res["error"], serde_json::Value::Null, "{res}");
    assert_eq!(res["text"], "Changed world to mare.");
    assert_eq!(std::fs::read_to_string(cwd.join("hello.txt")).unwrap(), "hello\nmare\n");
    // user, assistant(read), result, assistant(edit), result, assistant(final)
    assert_eq!(res["messages"].as_array().unwrap().len(), 6);
    host.shutdown().await;

    // --continue restores the same context from the JSONL session
    let host = Host::new(opts(serde_json::json!({ "continue": true }))).await.unwrap();
    let state = host.state().await;
    assert_eq!(state["message_count"], 6, "{state}");
    host.shutdown().await;
}
