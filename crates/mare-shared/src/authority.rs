//! Who a piece of host work acts for (SPEC 5.8.1 part two, access). Work a peer connection
//! starts indirectly — such as `commands.run` or a delegated session turn — runs inside a scope holding that
//! connection's grant, so a contract operation reached through it is authorized exactly as if
//! the peer had called it. Tasks spawned from the scope (`ctx:spawn`, `mare.task.spawn`) keep
//! it. Work outside any scope acts for the host and is not restricted here.
use std::{future::Future, rc::Rc};

/// `grant(service, method, access)`: may the scope's caller perform this contract operation?
pub type Grant = Rc<dyn Fn(&str, &str, &str) -> bool>;

tokio::task_local! {
    /// `None` inside [`act_for`]`(None, ..)`: explicitly acting for the host again.
    static GRANT: Option<Grant>;
    /// Identity of the connection/caller driving the current RPC or host work (never a security
    /// grant; used to bind pagination cursors to their originating caller under identical policy).
    static CALLER_OWNER: Option<String>;
}

/// Run `f` attributed to `owner` for caller-bound cursor/state checks.
pub async fn scope_caller_owner<F: Future>(owner: Option<String>, f: F) -> F::Output {
    CALLER_OWNER.scope(owner, f).await
}

/// The caller owner identity of the current scope, if any.
pub fn current_caller_owner() -> Option<String> {
    CALLER_OWNER.try_with(|o| o.clone()).ok().flatten()
}

/// Run `f` acting for the caller described by `grant`.
pub async fn scope<F: Future>(grant: Grant, f: F) -> F::Output {
    GRANT.scope(Some(grant), f).await
}

/// Run `f` acting for exactly `grant`: a peer's (`Some`) or the host's (`None`), even inside a
/// peer's scope. Unlike [`inherit`], `None` here sheds the surrounding scope. Only the kernel's
/// cordis host uses it (`mare-kernel` `lua_env/cordis_host.rs`): a callback runs with the rights
/// of whoever registered it, not of whoever triggers it (batch-10 §2.7.1); and `mare-kernel`
/// `plugins/hooks.lua` registers a remote policy hook under host authority after the connection
/// contract guard checks admission. Not reachable from plugins.
pub async fn act_for<F: Future>(grant: Option<Grant>, f: F) -> F::Output {
    GRANT.scope(grant, f).await
}

/// Synchronous counterpart to [`act_for`] for calling synchronous Lua services (such as
/// `policy:voter`) after an already-authorized boundary check.
pub fn act_for_sync<R>(grant: Option<Grant>, f: impl FnOnce() -> R) -> R {
    GRANT.sync_scope(grant, f)
}

/// Synchronous companion to [`act_for`]`(None, ..)` for kernel-owned non-yielding SPI hooks
/// (e.g. `baseline = true` snapshot cuts triggered from an authorized peer `events.subscribe`).
pub fn as_host<R>(f: impl FnOnce() -> R) -> R {
    GRANT.sync_scope(None, f)
}

/// The grant of the current scope, to carry into work spawned from it.
pub fn current() -> Option<Grant> {
    GRANT.try_with(|g| g.clone()).ok().flatten()
}

/// Run a spawned future with the grant captured where it was spawned.
pub async fn inherit<F: Future>(grant: Option<Grant>, f: F) -> F::Output {
    match grant {
        Some(grant) => GRANT.scope(Some(grant), f).await,
        None => f.await,
    }
}

/// Does the current work act for a connection with restricted access?
pub fn restricted() -> bool {
    GRANT.try_with(|g| g.is_some()).unwrap_or(false)
}

/// May the current scope's caller perform `service.method` (declared with `access`)?
pub fn permits(service: &str, method: &str, access: &str) -> bool {
    GRANT.try_with(|grant| grant.as_ref().is_none_or(|g| g(service, method, access))).unwrap_or(true)
}

/// `tokio::task::spawn_local` for runtime work: the new task acts for whoever spawned it. Every
/// task the host starts on behalf of Lua (spawns, select branches, timers, server handlers,
/// output callbacks) goes through here, so a peer's scope cannot be shed by starting a task. The
/// config transaction scope ([`crate::txn_scope`]) is carried the same way.
#[track_caller]
pub fn spawn_local<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    let owner = current_caller_owner();
    tokio::task::spawn_local(scope_caller_owner(
        owner,
        crate::txn_scope::inherit(crate::txn_scope::current(), inherit(current(), future)),
    ))
}
