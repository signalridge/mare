//! `file_ref.search`: the `@` completion's file index over RPC.

use super::*;

fn hits(client: &mut RpcClient, session_id: &str, params: Value) -> Vec<(String, bool)> {
    let mut params = params;
    params["session_id"] = json!(session_id);
    let found = client.call("file_ref.search", params);
    assert_eq!(found["truncated"], false, "{found}");
    let hit = |c: &Value| (c["path"].as_str().unwrap().to_string(), c["is_directory"].as_bool().unwrap());
    found["data"].as_array().unwrap_or_else(|| panic!("{found}")).iter().map(hit).collect()
}

/// Ports dim `crates/dim-app-server/tests/transport_flow/workspace_files.rs:337` (limits; mare
/// refuses 0 where dim clamps it), Codex `codex-rs/app-server/tests/suite/fuzzy_file_search.rs:220`
/// (order and fields; mare returns no score or indices) and Kimi Code
/// `packages/agent-core-v2/test/project/projectFs/fsService.test.ts:1115` (additional roots give
/// absolute paths).
#[test]
fn file_ref_search_ranks_workspace_files_and_returns_slash_separated_paths() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let write = |base: &std::path::Path, rel: &str, text: &str| {
        let path = base.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    std::fs::create_dir(root.path().join(".git")).unwrap(); // a repository: .gitignore applies
    write(root.path(), ".gitignore", "build/\n");
    write(root.path(), "README.md", "");
    // also matches "store", is indexed first and ranks lower
    write(root.path(), "a/stable_core.txt", "");
    write(root.path(), "app/src/state/store.ts", "");
    write(root.path(), "build/store.js", "");
    write(extra.path(), "lib/widget.ts", "");

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(root.path())
        .stderr(Stdio::null());
    let mut client = RpcClient::spawn_cmd(&mut cmd);
    client.call("initialize", json!({"protocol_version": "3.0", "capabilities": {}}));
    let session = client.session_id();

    let file = |path: &str| (path.to_string(), false);
    let store = hits(&mut client, &session, json!({"query": "store"}));
    assert_eq!(store, [file("app/src/state/store.ts"), file("a/stable_core.txt")]);
    let one = hits(&mut client, &session, json!({"query": "store", "limit": 1}));
    assert_eq!(one, [file("app/src/state/store.ts")]);
    let refused = client.call_err("file_ref.search", json!({"session_id": session, "query": "store", "limit": 0}));
    assert_eq!(refused["data"]["code"], "invalid_arguments", "{refused}");

    client.call("commands.run", json!({"line": format!("/add-dir {}", extra.path().display())}));
    let canonical = dunce::canonicalize(extra.path()).unwrap();
    let prefix = if cfg!(windows) {
        canonical.to_str().unwrap().replace('\\', "/")
    } else {
        canonical.to_str().unwrap().to_string()
    };
    let widget = hits(&mut client, &session, json!({"query": "widget"}));
    assert_eq!(widget, [file(&format!("{prefix}/lib/widget.ts"))]);
    let lib = hits(&mut client, &session, json!({"query": "lib/"}));
    assert!(lib.contains(&(format!("{prefix}/lib/"), true)), "{lib:?}");
    client.shutdown_and_wait();
}
