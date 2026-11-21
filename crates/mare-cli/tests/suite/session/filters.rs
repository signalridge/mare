//! RPC filter error coverage, following dsh tool-session-query.spec.ts:356-384.

use std::io::BufReader;
use std::process::Stdio;

use super::*;

#[test]
fn invalid_history_filters_return_invalid_arguments_over_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = \"faux/echo\" }\n").unwrap();
    let script = dir.path().join("faux.json");
    std::fs::write(&script, "[]").unwrap();

    let mut child = mare_cmd()
        .args(["-C", work.to_str().unwrap(), "--yolo", "--rpc"])
        .env("MARE_HOME", &home)
        .env("MARE_FAUX_SCRIPT", &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut rpc = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    let valid = rpc.call("session.search", json!({ "query": "needle" }), |_| json!(null));
    let cases = [
        (
            "missing timezone",
            "session.search",
            json!({ "query": "needle", "filters": { "created_at_from": "2026-07-24T10:00:00" } }),
        ),
        (
            "reversed time",
            "session.search",
            json!({ "query": "needle", "filters": { "created_at_from": "2026-07-25T00:00:00Z", "created_at_to": "2026-07-24T00:00:00Z" } }),
        ),
        ("empty ids", "session.search", json!({ "query": "needle", "filters": { "session_ids": [] } })),
        (
            "reversed sequence",
            "session.search_items",
            json!({ "session_id": "target", "query": "needle", "event_filters": { "seq_from": 2, "seq_to": 1 } }),
        ),
        (
            "empty event types",
            "session.search_items",
            json!({ "session_id": "target", "query": "needle", "event_filters": { "event_types": [] } }),
        ),
    ];
    let replies: Vec<_> =
        cases.into_iter().map(|(name, method, params)| (name, rpc.call(method, params, |_| json!(null)))).collect();
    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();

    assert!(valid["result"].is_object(), "valid search should reach the provider: {valid}");
    for (name, reply) in replies {
        assert_eq!(reply["error"]["code"], json!(-32602), "{name}: {reply}");
        assert_eq!(reply["error"]["data"]["code"], json!("invalid_arguments"), "{name}: {reply}");
        assert!(reply["error"]["message"].as_str().unwrap_or("").contains("QUERY_INVALID_FILTER"), "{name}: {reply}");
    }
}
