//! A sub-agent's proposed "always allow" rule, as the parent's approval dialog shows it and as
//! the parent persists it (SPEC §5.9 part six).
//!
//! Like Codex, the child proposes the rule and the parent keeps exactly what was approved: the
//! delegate forwards its `proposed_execpolicy_amendment` to the parent's prompt
//! (`core/src/codex_delegate.rs:519`, `:576`), the TUI option names the amendment's prefix
//! ("don't ask again for commands that start with …", `tui/src/bottom_pane/approval_overlay.rs:848-855`)
//! and the approval persists that same amendment (`core/src/session/handlers.rs:381-387` →
//! `core/src/exec_policy.rs:437`). The parent neither rebuilds nor validates it; instead the
//! dialog text is rendered from the rule's own fields (never the child's free-text
//! `description`), and the object rendered is snapshotted at display time and handed to the
//! persisting side under a one-time token. A rule arriving any other way with a sub-agent's call
//! (a later, different amendment) has no token and is not saved.

use std::collections::VecDeque;
use std::sync::Mutex;

use mlua::{Lua, Table, Value};
use serde_json::Value as J;

/// The rule as proposed, minus the child's display text: the object shown and persisted.
pub(crate) fn snapshot(verdict: &J) -> Option<J> {
    let mut rule = verdict.get("amendment").filter(|a| a.is_object())?.clone();
    if let Some(o) = rule.as_object_mut() {
        o.remove("description");
    }
    Some(rule)
}

/// Is `other` (an answer's amendment) the proposed rule, display text aside?
pub(crate) fn is(proposed: &J, other: &J) -> bool {
    snapshot(&serde_json::json!({ "amendment": other })).as_ref() == Some(proposed)
}

/// The dialog's text for `rule`, from its fields: what it matches (a command prefix or a tool),
/// the decision, the scope it widens to, where it applies and the arguments it excludes.
pub(crate) fn describe(rule: &J) -> String {
    use std::fmt::Write as _;
    // any field shown as it is: a string as written, anything else as JSON
    let show = |v: &J| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    let s = |k: &str| rule.get(k).filter(|v| !v.is_null()).map(show);
    let words = |k: &str| -> Vec<String> {
        rule.get(k).and_then(|v| v.as_array()).map(|a| a.iter().map(show).collect()).unwrap_or_default()
    };
    let argv = words("argv");
    let what = if !argv.is_empty() {
        format!("commands that start with `{}`", argv.join(" "))
    } else if let Some(tool) = s("tool") {
        format!("`{tool}` calls")
    } else {
        return format!("this rule: {rule}");
    };
    let mut text = match s("decision").as_deref() {
        Some("allow") => format!("don't ask again for {what}"),
        Some("prompt") => format!("always ask before {what}"),
        Some("forbidden") => format!("always refuse {what}"),
        other => format!("{} {what}", other.unwrap_or("(no decision)")),
    };
    if let Some(scope) = s("scope") {
        let _ = write!(text, ", with `{scope}` access");
    }
    if !argv.is_empty() {
        match s("cwd") {
            Some(cwd) => {
                let _ = write!(text, ", in {cwd}");
            }
            None => text.push_str(", in any directory"),
        }
        let deny = words("deny_args");
        if !deny.is_empty() {
            let _ = write!(text, " (not with {})", deny.join(" "));
        }
    }
    if let Some(expires) = s("expires").filter(|e| e != "never") {
        match expires.as_str() {
            "session" => text.push_str(", for this sub-agent's session"),
            e => {
                let _ = write!(text, ", expires {e}");
            }
        }
    }
    text
}

/// Rules shown in an approved dialog, waiting for the persisting side (oldest first, bounded).
#[derive(Default)]
struct Shown(Mutex<(u64, VecDeque<(u64, J)>)>);

const MAX_SHOWN: usize = 32;

/// Hand the approved, displayed `rule` to the persisting side: returns its one-time token.
pub(crate) fn approve(lua: &Lua, rule: &J) -> u64 {
    let Some(shown) = lua.app_data_ref::<Shown>() else { return 0 };
    let mut g = shown.0.lock().unwrap_or_else(|e| e.into_inner());
    g.0 += 1;
    let token = g.0;
    g.1.push_back((token, rule.clone()));
    if g.1.len() > MAX_SHOWN {
        g.1.pop_front();
    }
    token
}

/// `mare.agent.take_rule(token) -> rule | nil`: the rule the parent's dialog showed and the user
/// approved, once (the permissions plugin persists it).
pub(crate) fn install(lua: &Lua, agent: &Table) -> mlua::Result<()> {
    lua.set_app_data(Shown::default());
    agent.set(
        "take_rule",
        lua.create_function(|lua, token: Option<u64>| {
            let Some(token) = token else { return Ok(Value::Nil) };
            let Some(shown) = lua.app_data_ref::<Shown>() else { return Ok(Value::Nil) };
            let mut g = shown.0.lock().unwrap_or_else(|e| e.into_inner());
            match g.1.iter().position(|(t, _)| *t == token) {
                Some(i) => {
                    let (_, rule) = g.1.remove(i).unwrap_or_default();
                    drop(g);
                    mare_shared::lua::json_to_lua(lua, &rule)
                }
                None => Ok(Value::Nil),
            }
        })?,
    )
}
