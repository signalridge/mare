//! The built-in `permissions` plugin (SPEC §5.9): presets → sandbox + approval, untrusted
//! projects, confirmations, session approvals, argv prefix rules, unconfined tools, sub-agents,
//! headless and the disabled plugin. One focused test per behavior.
#![cfg(unix)]

use crate::common::*;
use mare_shared::ui::Mode;
use serde_json::{Value, json};

mod presets;
mod protected_paths;
mod rules;
mod scopes;
mod shell;
mod subagents;

/// a host with the permissions plugin enabled; `trusted` = project trust (SPEC §3.3)
async fn host(env: &TestEnv, trusted: bool, opts: Value, args: Value) -> std::sync::Arc<mare_host::Host> {
    let mut b = env
        .host()
        .config(json!({ "plugins": { "permissions": merge_into(json!({ "enabled": true }), opts) } }))
        .args(args);
    b.opts.project_trusted = trusted;
    let h = b.build().await;
    expose(&h);
    global(&h, "P", h.service_table("permissions").unwrap());
    h
}

fn merge_into(mut a: Value, b: Value) -> Value {
    merge(&mut a, b);
    a
}

/// the vote for a call through the real `tool/before` dispatch
const VOTE: &str = r#"
    function VOTE(call, info) return C:policy("tool/before", call, info or { side_effect = "external" }) end
    function BASH(cmd, scope, why)
        return { id = "c" .. math.random(1e9), name = "bash",
                 arguments = { command = cmd, sandbox_permissions = scope, justification = why } }
    end
"#;
