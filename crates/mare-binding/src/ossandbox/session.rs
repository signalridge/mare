//! The session's current policy, its inherited ceiling and the calls approved above it.
//!
// ---- the session's current policy (SPEC §3.6 / §5.9) ---------------------------------------------
// Set by the permissions plugin (`mare.proc.sandbox.set_current`, persisted per session through
// the session plugin); enforced by core for every primitive called inside a tool execution
// context ([`crate::exec_ctx`]). `None` = no sandbox (mare without a permissions plugin
// behaves like `yolo`). Calls in flight keep the policy they started with.

use std::path::Path;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU8, Ordering};

use mlua::Lua;

use super::{Backend, Cap, Denial, Policy, backend};

/// Each Lua VM owns its policy and generation. Child VMs run on separate threads but must never
/// change their parent's or a sibling's state.
#[derive(Default)]
pub(super) struct PolicyState(RwLock<PolicySnapshot>, GapAuthority);

/// Revocation clock shared with children; the lock orders parent revocation against publication.
#[derive(Clone)]
pub struct GapAuthority(Vec<Arc<RwLock<u64>>>);

impl Default for GapAuthority {
    fn default() -> Self {
        Self(vec![Arc::new(RwLock::new(0))])
    }
}

impl GapAuthority {
    fn revision(&self) -> Vec<u64> {
        self.0.iter().map(|v| *v.read().unwrap_or_else(|e| e.into_inner())).collect()
    }
}

pub fn gap_authority(lua: &Lua) -> Option<GapAuthority> {
    lua.app_data_ref::<PolicyState>().map(|s| {
        let g = s.0.read().unwrap_or_else(|e| e.into_inner());
        let mut chain = g.parent.as_ref().map(|p| p.0.clone()).unwrap_or_default();
        chain.extend(s.1.0.iter().cloned());
        GapAuthority(chain)
    })
}

pub fn set_parent_gap_authority(lua: &Lua, authority: Option<GapAuthority>) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        state.0.write().unwrap_or_else(|e| e.into_inner()).parent = authority;
    }
}

pub fn parent_gap_revision(lua: &Lua) -> Option<Vec<u64>> {
    lua.app_data_ref::<PolicyState>()
        .and_then(|s| s.0.read().unwrap_or_else(|e| e.into_inner()).parent.as_ref().map(GapAuthority::revision))
}

#[derive(Default)]
struct PolicySnapshot {
    current: Option<Policy>,
    generation: u64,
    ceiling: Option<Policy>,
    /// calls the parent's approval path approved above the ceiling (newest last, bounded)
    lifts: Vec<Lift>,
    gap_epoch: u64,
    pending_gap: Option<ChildGap>,
    active_gap: Vec<ChildGap>,
    gap_revision: u64,
    parent: Option<GapAuthority>,
}

/// A parent-approved gap belongs to exactly one child VM and sandbox generation.
#[derive(Clone)]
struct ChildGap {
    id: String,
    key: String,
    snapshot: String,
    generation: u64,
    backend: Backend,
    root: std::path::PathBuf,
    roots: Vec<std::path::PathBuf>,
    parent: Option<(GapAuthority, Vec<u64>)>,
}

/// An opaque, single-use approval owned by this VM. It cannot be reconstructed from a call ID.
#[derive(Clone)]
pub(crate) struct GapTicket {
    id: String,
    key: String,
    snapshot: String,
    epoch: u64,
    generation: u64,
    backend: Backend,
    requested: Policy,
    scope: Policy,
    service: (mlua::Table, mlua::Function),
    ceiling: Option<Policy>,
    parent: Option<(GapAuthority, Vec<u64>)>,
    phase: Arc<AtomicU8>, // 0 = ready, 1 = validating, 2 = spent
}
impl mlua::UserData for GapTicket {}

pub(crate) fn gap_revision(lua: &Lua) -> String {
    lua.app_data_ref::<PolicyState>()
        .map(|s| {
            let g = s.0.read().unwrap_or_else(|e| e.into_inner());
            format!("{}:{:?}", g.gap_revision, g.parent.as_ref().map(GapAuthority::revision).unwrap_or_default())
        })
        .unwrap_or_default()
}

fn parent_current(parent: &Option<(GapAuthority, Vec<u64>)>) -> bool {
    parent.as_ref().is_none_or(|(authority, expected)| authority.revision() == *expected)
}

pub(crate) fn has_gap(lua: &Lua, policy: &Policy) -> bool {
    let Some(state) = lua.app_data_ref::<PolicyState>() else { return false };
    let g = state.0.read().unwrap_or_else(|e| e.into_inner());
    g.active_gap.iter().any(|a| {
        a.generation == g.generation
            && a.backend == backend()
            && a.root == policy.root
            && a.roots == roots(policy)
            && parent_current(&a.parent)
    })
}

/// Claim a parent's staged answer, or prepare the main VM's already-approved answer.
/// Only code outside a tool context may create a ticket.
pub(crate) fn prepare_gap(
    lua: &Lua,
    id: String,
    key: String,
    snapshot: String,
    scope: Policy,
    policy: Policy,
    service: (mlua::Table, mlua::Function),
) -> Option<GapTicket> {
    if mare_shared::exec_ctx::current(lua).is_some()
        || !scope.accept_partial.contains(&Cap::FsProtect)
        || scope.root != policy.root
        || !policy
            .writable
            .iter()
            .all(|root| scope.writable.iter().any(|approved| crate::realpath::path_within(root, approved)))
    {
        return None;
    }
    let state = lua.app_data_ref::<PolicyState>()?;
    let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
    let parent = if g.ceiling.is_some() {
        let p = g.pending_gap.take()?;
        if p.id != id
            || p.key != key
            || p.snapshot != snapshot
            || p.generation != g.generation
            || p.backend != backend()
            || p.root != scope.root
            || p.roots != roots(&scope)
            || !parent_current(&p.parent)
        {
            return None;
        }
        p.parent
    } else {
        None
    };
    Some(GapTicket {
        id,
        key,
        snapshot,
        epoch: g.gap_epoch,
        generation: g.generation,
        backend: backend(),
        requested: policy,
        scope,
        service,
        // A gap choice is not approval for any other requested escalation, in either VM.
        ceiling: g.ceiling.clone().or_else(|| g.current.clone()),
        parent,
        phase: Arc::new(AtomicU8::new(0)),
    })
}

impl GapTicket {
    pub(crate) fn matches_service(&self, service: &mlua::Table, validator: &mlua::Function) -> bool {
        self.service.0.to_pointer() == service.to_pointer() && self.service.1.to_pointer() == validator.to_pointer()
    }
    pub(crate) fn matches(&self, id: &str, key: &str, snapshot: &str) -> bool {
        self.id == id && self.key == key && self.snapshot == snapshot
    }

    pub(crate) fn is_current(&self, lua: &Lua) -> bool {
        let Some(state) = lua.app_data_ref::<PolicyState>() else { return false };
        let g = state.0.read().unwrap_or_else(|e| e.into_inner());
        g.gap_epoch == self.epoch
            && g.generation == self.generation
            && backend() == self.backend
            && parent_current(&self.parent)
    }

    pub(crate) fn begin(&self, lua: &Lua) -> bool {
        if !self.is_current(lua) {
            self.spend();
            return false;
        }
        match self.phase.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => true,
            Err(1) => {
                // A validator cannot ignore a nested commit failure and publish afterwards.
                self.spend();
                false
            }
            Err(_) => false,
        }
    }

    pub(crate) fn poison_if_validating(&self) {
        let _ = self.phase.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub(crate) fn spend(&self) {
        self.phase.store(2, Ordering::SeqCst);
    }

    /// Calculate before publication; only fs_protect is added to an inherited ceiling.
    pub(crate) fn effective(&self) -> Policy {
        match &self.ceiling {
            Some(ceiling) => {
                let mut ceiling = ceiling.clone();
                if !ceiling.accept_partial.contains(&Cap::FsProtect) {
                    ceiling.accept_partial.push(Cap::FsProtect);
                }
                ceiling.intersect(&self.requested)
            }
            None => self.requested.clone(),
        }
    }

    pub(crate) fn publish(&self, lua: &Lua, finalize: impl FnOnce()) -> bool {
        let parent = self.parent.as_ref().map(|(authority, expected)| {
            (authority.0.iter().map(|v| v.read().unwrap_or_else(|e| e.into_inner())).collect::<Vec<_>>(), expected)
        });
        if parent.as_ref().is_some_and(|(actual, expected)| actual.iter().map(|v| **v).ne(expected.iter().copied())) {
            return false;
        }
        let Some(state) = lua.app_data_ref::<PolicyState>() else { return false };
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        if self.phase.load(Ordering::SeqCst) != 1
            || g.gap_epoch != self.epoch
            || g.generation != self.generation
            || backend() != self.backend
        {
            return false;
        }
        let scope = ChildGap {
            id: self.id.clone(),
            key: self.key.clone(),
            snapshot: self.snapshot.clone(),
            generation: self.generation,
            backend: self.backend,
            root: self.scope.root.clone(),
            roots: roots(&self.scope),
            parent: self.parent.clone(),
        };
        g.active_gap.retain(|a| !(a.backend == scope.backend && a.root == scope.root && a.roots == scope.roots));
        g.active_gap.push(scope);
        g.gap_revision = g.gap_revision.wrapping_add(1);
        finalize();
        true
    }
}

fn roots(policy: &Policy) -> Vec<std::path::PathBuf> {
    let mut roots = policy.writable.clone();
    roots.sort();
    roots
}

/// Host-only: stage the precise parent's approval; it is not yet an effective grant.
pub fn stage_child_gap(
    lua: &Lua,
    epoch: u64,
    parent_revision: Option<Vec<u64>>,
    id: &str,
    key: &str,
    snapshot: &str,
    policy: &Policy,
) {
    let Some(state) = lua.app_data_ref::<PolicyState>() else { return };
    let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
    if g.gap_epoch != epoch || g.ceiling.is_none() || !policy.accept_partial.contains(&Cap::FsProtect) {
        return;
    }
    let parent = match (&g.parent, parent_revision) {
        (Some(authority), Some(revision)) if authority.revision() == revision => Some((authority.clone(), revision)),
        (None, None) => None,
        _ => return,
    };
    g.pending_gap = Some(ChildGap {
        id: id.into(),
        key: key.into(),
        snapshot: snapshot.into(),
        generation: g.generation,
        backend: backend(),
        root: policy.root.clone(),
        roots: roots(policy),
        parent,
    });
}

/// Host-only: capture before requesting approval, so an answer after a switch is stale.
pub fn child_gap_epoch(lua: &Lua) -> u64 {
    lua.app_data_ref::<PolicyState>()
        .map(|state| state.0.read().unwrap_or_else(|e| e.into_inner()).gap_epoch)
        .unwrap_or_default()
}

/// Remove a cancelled call's unclaimed parent approval.
pub fn discard_child_gap(lua: &Lua, id: &str, key: &str) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        if g.pending_gap.as_ref().is_some_and(|p| p.id == id && p.key == key) {
            g.pending_gap = None;
        }
    }
}

/// Host-only: session boundaries revoke the approval even when no sandbox is reset.
pub fn clear_child_gap(lua: &Lua) {
    if let Some(state) = lua.app_data_ref::<PolicyState>() {
        let mut authority = state.1.0[0].write().unwrap_or_else(|e| e.into_inner());
        let mut g = state.0.write().unwrap_or_else(|e| e.into_inner());
        g.pending_gap = None;
        g.active_gap.clear();
        g.gap_epoch = g.gap_epoch.wrapping_add(1);
        g.gap_revision = g.gap_revision.wrapping_add(1);
        *authority = authority.wrapping_add(1);
    }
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
        g.pending_gap = None;
        g.active_gap.clear();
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
    let index =
        g.lifts.iter().rposition(|l| l.key == key && (l.call_id.is_none() || l.call_id.as_deref() == call_id))?;
    Some(g.lifts[index].policy.clone())
}

pub fn enforce_ceiling(lua: &Lua, policy: Option<Policy>) -> Option<Policy> {
    enforce_ceiling_with_gap(lua, policy).0
}

/// The parent revision used by a reused gap must still hold when the call is frozen.
#[derive(Clone)]
pub(crate) struct GapReuse(Option<(GapAuthority, Vec<u64>)>);

impl GapReuse {
    pub(crate) fn finish<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let Some((authority, expected)) = &self.0 else { return Some(f()) };
        let guards = authority.0.iter().map(|v| v.read().unwrap_or_else(|e| e.into_inner())).collect::<Vec<_>>();
        if guards.iter().map(|v| **v).ne(expected.iter().copied()) {
            return None;
        }
        Some(f())
    }
}

pub(crate) fn enforce_ceiling_with_gap(lua: &Lua, policy: Option<Policy>) -> (Option<Policy>, Option<GapReuse>) {
    let mut limit = ceiling(lua);
    let mut reuse = None;
    if let (Some(p), Some(limit), Some(state)) = (&policy, &mut limit, lua.app_data_ref::<PolicyState>()) {
        let g = state.0.read().unwrap_or_else(|e| e.into_inner());
        if let Some(gap) = g.active_gap.iter().find(|a| {
            a.generation == g.generation
                && a.backend == backend()
                && a.root == p.root
                && a.roots == roots(p)
                && parent_current(&a.parent)
        }) && !limit.accept_partial.contains(&Cap::FsProtect)
        {
            limit.accept_partial.push(Cap::FsProtect);
            reuse = Some(GapReuse(gap.parent.clone()));
        }
    }
    let policy = match (policy, limit) {
        // `intersect` keeps the left-hand opaque Seatbelt profile when both sides have one:
        // the inherited profile must therefore be the left side.
        (Some(p), Some(limit)) => Some(limit.intersect(&p)),
        (None, Some(limit)) => Some(limit),
        (p, None) => p,
    };
    (policy, reuse)
}

pub fn set_current(lua: &Lua, p: Option<Policy>) -> Option<Policy> {
    clear_child_gap(lua);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ossandbox::Network;

    fn setup() -> (Lua, Policy) {
        let lua = Lua::new();
        lua.set_app_data(PolicyState::default());
        let spec: mlua::Value = lua.load(r#"return { level = "workspace-write", network = false }"#).eval().unwrap();
        let policy = Policy::from_lua(&lua, &spec, &std::env::current_dir().unwrap()).unwrap().unwrap();
        set_inherited_ceiling(&lua, Some(policy.clone()));
        (lua, policy)
    }

    fn stage(lua: &Lua, requested: &Policy) {
        stage_child_gap(lua, child_gap_epoch(lua), parent_gap_revision(lua), "id", "key", "snapshot", requested);
    }

    fn claim(lua: &Lua, requested: &Policy) -> Option<GapTicket> {
        prepare_gap(
            lua,
            "id".into(),
            "key".into(),
            "snapshot".into(),
            requested.clone(),
            requested.clone(),
            service(lua),
        )
    }

    fn service(lua: &Lua) -> (mlua::Table, mlua::Function) {
        (lua.create_table().unwrap(), lua.create_function(|_, ()| Ok(true)).unwrap())
    }

    #[test]
    fn child_gap_ticket_is_single_use_and_preserves_other_limits() {
        let (lua, ceiling) = setup();
        let mut requested = ceiling;
        requested.accept_partial.push(Cap::FsProtect);
        requested.network = Network::Open;
        assert!(claim(&lua, &requested).is_none());
        stage(&lua, &requested);
        let ticket = claim(&lua, &requested).unwrap();
        assert!(!has_gap(&lua, &requested));
        assert!(ticket.matches("id", "key", "snapshot"));
        assert!(!ticket.matches("id", "key", "different"));
        let effective = ticket.effective();
        assert!(effective.accept_partial.contains(&Cap::FsProtect));
        assert!(matches!(effective.network, Network::Proxy(_)));
        assert!(ticket.begin(&lua));
        assert!(!ticket.begin(&lua), "validation cannot reenter");
        assert!(!ticket.publish(&lua, || {}), "reentry must poison the outer publication");
        stage(&lua, &requested);
        let ticket = claim(&lua, &requested).unwrap();
        assert!(ticket.begin(&lua));
        assert!(ticket.publish(&lua, || {}));
        ticket.spend();
        assert!(!ticket.begin(&lua), "a published ticket cannot be replayed");
        assert!(has_gap(&lua, &requested));
        let mut different = requested.clone();
        different.writable.push(different.root.join("other"));
        assert!(!has_gap(&lua, &different));
        let state = lua.app_data_ref::<PolicyState>().unwrap();
        state.0.write().unwrap().active_gap[0].backend =
            if backend() == Backend::None { Backend::Bwrap } else { Backend::None };
        drop(state);
        assert!(!has_gap(&lua, &requested));
    }

    #[test]
    fn discarded_gap_and_stale_ticket_do_not_survive_call_identity_reuse() {
        let (lua, ceiling) = setup();
        let mut requested = ceiling.clone();
        requested.accept_partial.push(Cap::FsProtect);
        let epoch = child_gap_epoch(&lua);
        stage(&lua, &requested);
        discard_child_gap(&lua, "id", "key");
        assert!(claim(&lua, &requested).is_none());
        stage(&lua, &requested);
        assert!(
            prepare_gap(
                &lua,
                "id".into(),
                "key".into(),
                "different snapshot".into(),
                requested.clone(),
                requested.clone(),
                service(&lua)
            )
            .is_none()
        );
        assert!(claim(&lua, &requested).is_none(), "a mismatched claim consumes the pending answer");
        stage(&lua, &requested);
        let ticket = claim(&lua, &requested).unwrap();
        assert!(ticket.begin(&lua));
        set_current(&lua, Some(ceiling));
        assert!(!ticket.publish(&lua, || {}));
        ticket.spend();
        assert!(!has_gap(&lua, &requested));
        stage_child_gap(&lua, epoch, parent_gap_revision(&lua), "id", "key", "snapshot", &requested);
        assert!(claim(&lua, &requested).is_none());
    }

    #[test]
    fn staged_and_active_gaps_are_private_to_each_vm() {
        let (first, ceiling) = setup();
        let (second, _) = setup();
        let mut requested = ceiling;
        requested.accept_partial.push(Cap::FsProtect);
        stage(&first, &requested);
        assert!(claim(&second, &requested).is_none());
        let ticket = claim(&first, &requested).unwrap();
        assert!(ticket.begin(&first) && ticket.publish(&first, || {}));
        ticket.spend();
        assert!(has_gap(&first, &requested));
        assert!(!has_gap(&second, &requested));
    }

    #[test]
    fn parent_revocation_invalidates_pending_and_active_child_tickets() {
        let (parent, _) = setup();
        let (child, ceiling) = setup();
        let authority = gap_authority(&parent).unwrap();
        set_parent_gap_authority(&child, Some(authority.clone()));
        let mut requested = ceiling;
        requested.accept_partial.push(Cap::FsProtect);
        let revision = parent_gap_revision(&child);
        clear_child_gap(&parent);
        stage_child_gap(&child, child_gap_epoch(&child), revision, "id", "key", "snapshot", &requested);
        assert!(claim(&child, &requested).is_none(), "an answer from an old parent policy is stale");
        stage(&child, &requested);
        let ticket = claim(&child, &requested).unwrap();
        assert!(ticket.begin(&child));
        assert!(ticket.publish(&child, || {
            assert!(authority.0[0].try_write().is_err(), "parent revocation must not race publication");
        }));
        ticket.spend();
        assert!(has_gap(&child, &requested));
        let (effective, reuse) = enforce_ceiling_with_gap(&child, Some(requested.clone()));
        assert!(effective.unwrap().accept_partial.contains(&Cap::FsProtect));
        let reuse = reuse.expect("reused gap must retain the parent revision");
        assert!(reuse.finish(|| authority.0[0].try_write().is_err()).unwrap());
        let version = gap_revision(&child);
        clear_child_gap(&parent);
        assert!(reuse.finish(|| ()).is_none(), "revocation before freezing must refuse the call");
        assert!(!has_gap(&child, &requested));
        assert_ne!(gap_revision(&child), version, "a parent policy change invalidates child snapshots");
    }

    #[test]
    fn ancestor_revocation_reaches_nested_child_authority() {
        let (ancestor, _) = setup();
        let (parent, _) = setup();
        let (child, ceiling) = setup();
        set_parent_gap_authority(&parent, gap_authority(&ancestor));
        set_parent_gap_authority(&child, gap_authority(&parent));
        let mut requested = ceiling;
        requested.accept_partial.push(Cap::FsProtect);
        stage(&child, &requested);
        let ticket = claim(&child, &requested).unwrap();
        assert!(ticket.begin(&child) && ticket.publish(&child, || {}));
        ticket.spend();
        assert!(has_gap(&child, &requested));
        clear_child_gap(&ancestor);
        assert!(!has_gap(&child, &requested));
    }

    #[test]
    fn approved_scope_allows_a_narrower_call_without_accepting_a_new_root() {
        let (lua, ceiling) = setup();
        let mut scope = ceiling.clone();
        scope.accept_partial.push(Cap::FsProtect);
        let mut narrower = ceiling;
        narrower.level = crate::ossandbox::Level::ReadOnly;
        narrower.writable.clear();
        stage(&lua, &scope);
        let ticket =
            prepare_gap(&lua, "id".into(), "key".into(), "snapshot".into(), scope.clone(), narrower, service(&lua))
                .unwrap();
        assert_eq!(ticket.effective().level, crate::ossandbox::Level::ReadOnly);
        assert!(ticket.begin(&lua) && ticket.publish(&lua, || {}));
        ticket.spend();
        assert!(has_gap(&lua, &scope), "the stored scope is the one actually approved");

        let mut wider = scope.clone();
        wider.writable.push(scope.root.parent().unwrap().join("not-approved"));
        stage(&lua, &scope);
        assert!(prepare_gap(&lua, "id".into(), "key".into(), "snapshot".into(), scope, wider, service(&lua)).is_none());
    }
}
