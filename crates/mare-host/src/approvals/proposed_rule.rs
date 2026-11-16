//! A sub-agent's proposed "always allow" rule, as the parent's approval dialog shows it and as
//! the parent persists it (SPEC §5.9 part six).
//!
//! Like Codex, the child proposes the rule and the parent keeps exactly what was approved: the
//! delegate forwards its `proposed_execpolicy_amendment` to the parent's prompt
//! (`core/src/codex_delegate.rs:519`, `:576`), the TUI option names the amendment's prefix
//! ("don't ask again for commands that start with …", `tui/src/bottom_pane/approval_overlay.rs:848-855`)
//! and the approval persists that same amendment (`core/src/session/handlers.rs:381-387` →
//! `core/src/exec_policy.rs:437`). The parent neither rebuilds nor validates it; instead the
//! object is snapshotted at display time (the child's free-text `description` removed), the
//! dialog (the agent-approvals plugin) renders its text from a copy of the snapshot's fields,
//! and the snapshot itself — never anything the dialog answers — is handed to the persisting
//! side under a one-time token. A rule arriving any other way with a sub-agent's call
//! (a later, different amendment) has no token and is not saved.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{Lua, Table, Value};
use serde_json::Value as J;

pub(crate) const COMMIT_PENDING: u8 = 0;
pub(crate) const COMMIT_COMMITTED: u8 = 1;
pub(crate) const COMMIT_CANCELLED: u8 = 2;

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

/// Rules shown in an approved dialog, waiting for the persisting side (oldest first, bounded).
#[derive(Default)]
struct Shown(Mutex<(u64, mare_shared::once::OneTimeRegistry<u64, (), (J, Arc<AtomicU8>)>)>);

/// Hand the approved, displayed `rule` to the persisting side: returns its one-time token and
/// commit-state handle so cancellation and rule persistence coordinate atomically.
pub(crate) fn approve(lua: &Lua, rule: &J) -> (u64, Arc<AtomicU8>) {
    let state = Arc::new(AtomicU8::new(COMMIT_PENDING));
    let Some(shown) = lua.app_data_ref::<Shown>() else {
        return (0, state);
    };
    let mut g = shown.0.lock().unwrap_or_else(|e| e.into_inner());
    g.0 += 1;
    let token = g.0;
    g.1.insert(token, (), (rule.clone(), state.clone()));
    (token, state)
}

/// Revoke a previously issued one-time rule token (e.g. if the sub-agent cancelled before commit).
pub(crate) fn revoke(lua: &Lua, token: u64) {
    let Some(shown) = lua.app_data_ref::<Shown>() else { return };
    let mut g = shown.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, state)) = g.1.take(&token, &()) {
        let _ = state.compare_exchange(COMMIT_PENDING, COMMIT_CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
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
            let entry = g.1.take(&token, &());
            drop(g);
            match entry {
                Some((rule, state))
                    if state
                        .compare_exchange(COMMIT_PENDING, COMMIT_COMMITTED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok() =>
                {
                    mare_shared::lua::json_to_lua(lua, &rule)
                }
                _ => Ok(Value::Nil),
            }
        })?,
    )
}
