//! Built-in tools through the tools service (pi tool tests: read/edit/write/ls, truncation,
//! bash exit codes; Codex tool cancellation).

use crate::common::*;
use serde_json::json;

mod apply_patch;
mod bash_shell;
mod edit;
mod execution;
mod read_write_ls;
mod result_sanitization;
mod shell_lifecycle;

/// Run one tool call through the tools service and return its result as JSON.
pub(super) async fn call(h: &mare_host::Host, name: &str, args: serde_json::Value) -> serde_json::Value {
    global(
        h,
        "CALL",
        mare_shared::lua::json_to_lua(h.lua(), &json!({ "id": "t1", "name": name, "arguments": args })).unwrap(),
    );
    let v: mlua::Value = eval(h, "return T:execute(nil, CALL, {})").await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

pub(super) fn text(r: &serde_json::Value) -> String {
    match &r["content"] {
        serde_json::Value::String(s) => s.clone(),
        c => c.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

pub(super) async fn host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().no_session().build().await;
    expose(&h);
    h
}
