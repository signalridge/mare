//! Built-in plugin behaviour: read-only tool calls batch in one turn, and `agent/turn-stopping`
//! can keep the loop going (goal / Ralph loops).

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[tokio::test]
async fn turn_stopping_and_readonly_batch() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    std::fs::write(cwd.join("a.txt"), "alpha\n").unwrap();
    std::fs::create_dir(cwd.join("d")).unwrap();
    let script = serde_json::json!([
        { "tool_calls": [
            { "name": "read", "arguments": { "path": "a.txt" } },
            { "name": "ls", "arguments": { "path": "d" } }
        ] },
        { "text": "first" },
        { "text": "second" }
    ]);
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let host = Host::new(HostOptions {
        cwd,
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo", "plugins": { "provider-faux": { "script": script } } }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    // a listener that asks for exactly one more turn
    let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
    host.lua().globals().set("CTX", ctx).unwrap();
    host.lua()
        .load(
            r#"local n = 0
        CTX:on("agent/turn-stopping", function() n = n + 1; if n == 1 then return { message = "continue" } end end)"#,
        )
        .exec()
        .unwrap();

    let res = host.prompt("go", serde_json::json!({})).await.unwrap();
    assert_eq!(res["error"], serde_json::Value::Null, "{res}");
    assert_eq!(res["text"], "second", "turn-stopping kept the loop going");
    let msgs = res["messages"].as_array().unwrap();
    // user, assistant(2 calls), result(read), result(ls), assistant(first), user(continue), assistant(second)
    assert_eq!(msgs.len(), 7, "{res}");
    assert_eq!(msgs[2]["tool_name"], "read");
    assert_eq!(msgs[3]["tool_name"], "ls");
    assert!(msgs[2]["content"][0]["text"].as_str().unwrap().contains("alpha"));
    assert_eq!(msgs[5]["content"][0]["text"], "continue");
    host.shutdown().await;
}
