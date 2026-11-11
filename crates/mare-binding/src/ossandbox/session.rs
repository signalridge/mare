//! The session's current policy, its inherited ceiling and the calls approved above it.
//!
// ---- the session's current policy (SPEC §3.6 / §5.9) ---------------------------------------------
// Set by the permissions plugin (`mare.proc.sandbox.set_current`, persisted per session through
// the session plugin); enforced by core for every primitive called inside a tool execution
// context ([`crate::exec_ctx`]). `None` = no sandbox (mare without a permissions plugin
// behaves like `yolo`). Calls in flight keep the policy they started with.

use std::path::Path;
use std::sync::RwLock;

use mlua::Lua;

use super::{Denial, Policy};

/// Each Lua VM owns its policy and generation. Child VMs run on separate threads but must never
/// change their parent's or a sibling's state.
#[derive(Default)]
pub(super) struct PolicyState(RwLock<PolicySnapshot>);

#[derive(Default)]
struct PolicySnapshot {
    current: Option<Policy>,
    generation: u64,
    ceiling: Option<Policy>,
    /// calls the parent's approval path approved above the ceiling (newest last, bounded)
    lifts: Vec<Lift>,
}

/// A child call the parent's approval path approved (SPEC §5.9 part six): it runs with the policy
/// it was approved under, not clipped to the inherited ceiling — the same escalation the main
/// agent gets. `call_id = None` covers every identical call (an "allow for this session" or
/// "remember" answer); `policy = None` = approved to run unconfined.
#[derive(Clone)]
struct Lift {
    call_id: Option<String>,
    key: String,
    policy: Option<Policy>,
}

const MAX_LIFTS: usize = 64;

pub fn current(lua: &Lua) -> Option<Policy> {
    lua.app_data_ref::<PolicyState>()
        .and_then(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).current.clone())
}

/// The current policy generation (changes whenever `set_current` runs).
pub fn generation(lua: &Lua) -> u64 {
    lua.app_data_ref::<PolicyState>()
        .map(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).generation)
        .unwrap_or_default()
}

/// Replace the current policy; takes effect from the next call.
pub fn ceiling(lua: &Lua) -> Option<Policy> {
    lua.app_data_ref::<PolicyState>()
        .and_then(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).ceiling.clone())
}

/// Install an immutable inherited ceiling before any child plugins are loaded.
pub fn set_inherited_ceiling(lua: &Lua, policy: Option<Policy>) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        g.current = policy.clone();
        g.ceiling = policy;
        g.generation = g.generation.wrapping_add(1);
    }
}

/// Record an approval answered by the parent for a child call (only meaningful under an
/// inherited ceiling; host-side, so nothing in the child VM can grant itself one). `key` is the
/// call's approval key (tool, arguments, cwd); `call_id = None` approves every identical call.
pub fn lift_ceiling(lua: &Lua, call_id: Option<&str>, key: &str, policy: Option<Policy>) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        if g.ceiling.is_none() {
            return;
        }
        let call_id = call_id.map(str::to_string);
        g.lifts.retain(|l| !(l.key == key && l.call_id == call_id));
        g.lifts.push(Lift { call_id, key: key.to_string(), policy });
        if g.lifts.len() > MAX_LIFTS {
            g.lifts.remove(0);
        }
    }
}

/// The approved limit for a call running under a lifted ceiling: `Some(limit)` (where `None`
/// inside means unconfined) or `None` when the ceiling applies as usual.
pub fn lifted(lua: &Lua, call_id: Option<&str>, key: &str) -> Option<Option<Policy>> {
    let state = lua.app_data_ref::<PolicyState>()?;
    let g = state.0.read().unwrap_or_else(|e| e.into_inner());
    g.lifts
        .iter()
        .rev()
        .find(|l| l.key == key && (l.call_id.is_none() || l.call_id.as_deref() == call_id))
        .map(|l| l.policy.clone())
}

pub fn enforce_ceiling(lua: &Lua, policy: Option<Policy>) -> Option<Policy> {
    match (policy, ceiling(lua)) {
        // `intersect` keeps the left-hand opaque Seatbelt profile when both sides have one:
        // the inherited profile must therefore be the left side.
        (Some(p), Some(limit)) => Some(limit.intersect(&p)),
        (None, Some(limit)) => Some(limit),
        (p, None) => p,
    }
}

pub fn set_current(lua: &Lua, p: Option<Policy>) -> Option<Policy> {
    let p = enforce_ceiling(lua, p);
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        g.current = p.clone();
        g.generation = g.generation.wrapping_add(1);
    }
    p
}

/// Check against the current policy (always allowed when unconfined).
pub fn check_current(lua: &Lua, op: &str, target: &str, cwd: &Path) -> Result<(), Denial> {
    match current(lua) {
        Some(p) => p.check(op, target, cwd),
        None => Ok(()),
    }
}
