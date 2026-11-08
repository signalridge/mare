//! Session tree: branching with set_leaf keeps both branches in one file; fork copies the path.

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[tokio::test]
async fn branch_and_fork() {
    tokio::task::LocalSet::new().run_until(branch_and_fork_inner()).await
}

async fn branch_and_fork_inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let host = Host::new(HostOptions {
        cwd: std::fs::canonicalize(work.path()).unwrap(),
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    host.prompt("one", serde_json::json!({})).await.unwrap();
    host.prompt("two", serde_json::json!({})).await.unwrap();
    let lua = host.lua().clone();
    lua.globals().set("S", host.service_table("session").unwrap()).unwrap();
    lua.globals().set("A", host.service_table("agent").unwrap()).unwrap();
    // branch from before "two": move the leaf to the first answer, then prompt "three"
    let n: i64 = lua
        .load(
            r#"
            local path = S:path_to(nil, nil)
            -- path: user one, assistant, user two, assistant
            S:set_leaf(nil, path[2].id)
            return #A:messages(nil)
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_eq!(n, 2, "context rebuilt from the chosen branch point");
    host.prompt("three", serde_json::json!({})).await.unwrap();
    let (users, path_len, file): (i64, i64, String) = lua
        .load(
            r#"
            local users = 0
            for _, e in ipairs(S:entries(nil)) do
                if e.type == "message" and e.message.role == "user" then users = users + 1 end
            end
            return users, #S:path_to(nil, nil), S:info(nil).path
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_eq!(users, 3, "both branches are kept in the tree");
    assert_eq!(path_len, 4, "current path: one, answer, three, answer");
    // fork from the latest user message: new file containing only the path before it
    let (forked_path, msgs): (String, i64) = lua
        .load(
            r#"
            local path = S:path_to(nil, nil)
            S:fork(nil, path[3].id)
            return S:info(nil).path, #A:messages(nil)
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert_ne!(forked_path, file);
    assert_eq!(msgs, 2);
    assert!(std::path::Path::new(&forked_path).exists());
    host.shutdown().await;
}
