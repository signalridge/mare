//! Plugin kernel (Cordis-style).
//!
//! * every plugin gets its own `ctx`; everything registered through it is reclaimed on dispose
//! * services: `ctx:provide(name, impl)` / `inject = {...}`; later providers shadow earlier ones;
//! * events: `emit` (notify all), `bail` (first non-nil wins), `waterfall` (sequential rewrite)
//! * static dependency resolution at startup (topological sort, cycles are an error)
//! * `/reload [plugin]` disposes and re-applies (plus dependents)

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, Weak};

use mlua::{Function, Lua, LuaSerdeExt, Table, Value};
use tokio::task::AbortHandle;

use crate::dispatch::services::PRELUDE;
use crate::dispatch::tap::{HeadlessTap, ReliableTap, Tap};
use crate::lua_env::modules::Modules;

mod bytecode;
mod dispatch;
mod lua_env;
mod plugins;
mod problems;
mod resources;
mod source;

pub use bytecode::{compile_cached, loader_prune, loader_prune_if_due, loader_prune_if_due_at, loader_reset};
pub use dispatch::bus::{HostOn, HostVoter, ListenOptions};
pub use dispatch::contracts;
pub use dispatch::events::recent_events;
pub use dispatch::policy::PolicyOptions;

/// The policy service's decision points: what a voter may be registered on (init.lua's
/// `mare.policy.voter` checks its point against them before the config is committed).
pub fn policy_points() -> &'static [&'static str] {
    dispatch::policy::POLICY_POINTS
}
pub use dispatch::remote::RemoteChannel;
pub use dispatch::runtime_fields::{ProjectedEventArgs, answer_to_lua, project_event_args, restore_event_result};
pub use dispatch::service_rpc::{
    ErrorValue, SERVICE_SCHEMA_MAX_BYTES, ServiceCallError, internal_error, release_disposer,
};
pub use dispatch::tap::{
    HeadlessEvent, HeadlessFilter, HeadlessRecord, HeadlessSelection, HeadlessTapHandle, ReliableEvent, TAP_CAPACITY,
    TapEvent,
};
pub use dispatch::timing::{SLOW_CALLBACK, timed};
pub use lua_env::modules::set_builtin_modules;
pub use lua_env::watchdog::install_watchdog;
pub use plugins::ESSENTIAL_SERVICES;
pub use plugins::ctx_api::{legacy_ctx, root_ctx, test_ctx};
pub use plugins::overrides::OverrideRefusal;
pub use plugins::prims::DEFAULT_POLICY_TIMEOUT;
pub use plugins::reload::ReloadHold;
pub use plugins::reload::ReloadReport;
pub use plugins::tree::PluginTreeRow;
pub use source::{Declared, Origin, PluginDef, PluginSource, ServiceContract};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum PolicyFold {
    #[default]
    Restrictive,
    Approval,
    Affirmative,
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct PolicyMetadata {
    pub fold: PolicyFold,
    pub permissions: bool,
}
/// The policy fold of the built-in approval points (an event not listed folds restrictively).
fn builtin_event_metadata() -> HashMap<String, PolicyMetadata> {
    [
        ("tool/approval", PolicyFold::Approval, true),
        ("tool/approval-host", PolicyFold::Approval, true),
        ("net/approval", PolicyFold::Affirmative, false),
        ("net/approval-host", PolicyFold::Affirmative, false),
    ]
    .into_iter()
    .map(|(name, fold, permissions)| (name.to_owned(), PolicyMetadata { fold, permissions }))
    .collect()
}

struct ServiceEntry {
    ctx: u64,
    /// unique per `provide` call: a watcher ([`Watcher`]) reruns when the top entry changes
    seq: u64,
    /// (origin priority, load index): builtin < package < user < project, then load order
    rank: (u8, usize),
    value: Value,
    contract: ServiceContract,
    lifetime: tokio_util::sync::CancellationToken,
    exports: Option<dispatch::service_rpc::ServiceExports>,
    /// backend runs outside local confinement (a remote provider)
    unconfined: bool,
    /// contract methods the provider implements, read once at registration with the same
    /// `Table::get` the validation uses (so `__index` providers count), never under the lock
    implemented: std::collections::BTreeSet<String>,
}

/// A held disposer; `None` once released.
type Registration = std::rc::Rc<tokio::sync::Mutex<Option<Function>>>;

struct CtxState {
    plugin: String,
    rank: (u8, usize),
    disposers: Vec<Function>,
    tasks: Vec<AbortHandle>,
    disposed: bool,
    cancel: tokio_util::sync::CancellationToken,
    config: Option<Table>,
    /// disposers kept for JSON callers of registering service methods, by registration id; the
    /// lock serializes releases of one registration (release, retry, ctx disposal)
    registrations: std::collections::BTreeMap<String, Registration>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    defs: Vec<PluginDef>,
    /// `/reload config`: the definitions [`Kernel::prepare_changed_defs`] replaced, until the
    /// rows are applied — one whose new definition fails runs on its previous one again
    /// (`restored`), and its definition goes back with it
    rows_prior: HashMap<String, PluginDef>,
    /// what every definition read for the current config declares, the ones left out
    /// (`enabled = false`, `plugins.preset`) included ([`Kernel::set_declared`])
    declared: Vec<Declared>,
    /// plugin name -> ctx id (active only)
    active: HashMap<String, u64>,
    /// plugin name -> the `cfg` table its fiber received (the loader's mark_active): a runtime
    /// write of an option declared `apply = "live"`/`"next_op"` updates it in place (SPEC 5.8.2 第 6 条)
    cfgs: HashMap<String, mlua::Table>,
    /// activation order (names)
    order: Vec<String>,
    /// Rust-side registrations on the bus (`Kernel::listen`): id -> owner
    bus_registrations: HashMap<u64, u64>,
    services: HashMap<String, Vec<ServiceEntry>>,
    /// Built-in service contracts loaded independently of provider implementations.
    contracts: std::collections::BTreeMap<String, ServiceContract>,
    /// plugin name -> the services it called `ctx:provide` for since its latest apply, declared
    /// or not (refused): kept after a failure, so the host can tell a failed replacement of a
    /// core service (dsh/cordis marks a provider when `ctx.provide` runs)
    provided: HashMap<String, Vec<String>>,
    ctxs: HashMap<u64, CtxState>,
    taps: Vec<Tap>,
    reliable_taps: Vec<ReliableTap>,
    headless_taps: Vec<HeadlessTap>,
    event_metadata: HashMap<String, PolicyMetadata>,
    /// events whose listeners take part in a security decision: the policy service's points and
    /// every event dispatched as policy or rewrite. Only a listener change on one of these moves
    /// the policy epoch (an approval's fingerprint), see [`Kernel::bump_policy_epoch_for`]
    policy_events: std::collections::HashSet<String>,
    /// failures / skips for diagnostics
    problems: Vec<String>,
    /// (plugin, what failed) with a problem line: every handler error is notified (SPEC §3.6
    /// part five); the line keeps the latest one
    handler_errors: std::collections::HashSet<(String, String)>,
    /// JSON callers' registrations whose disposer failed when their owner was disposed:
    /// retried on the next disposal and at shutdown until released
    pending_releases: Vec<(String, Registration)>,
}

pub struct KernelInner {
    lua: Lua,
    /// plugin implementation modules (two-layer plugins, SPEC §3.2.1): `<plugin>/lua/` dirs
    /// searched by `require`, and which plugin owns each loaded module (cleared on dispose)
    modules: Mutex<Modules>,
    state: Mutex<State>,
    config: Mutex<serde_json::Value>,
    make_proxy: Function,
    /// the poisoned-session admission barrier for service methods, `(service, method)`: raises
    /// unless the session is healthy or the method is one a poisoned session still allows
    /// (diagnostics, abort); the kernel's proxies call it, and the tree's through `prims.barrier`
    barrier_check: Function,
    pinned_view: Function,
    /// number of reloads in progress: tool calls wait until it drops to 0 (SPEC §3.6)
    reloading: tokio::sync::watch::Sender<u32>,
    reload_gate: Arc<tokio::sync::Mutex<()>>,
    reload_generation: AtomicU64,
    policy_epoch: AtomicU64,
    reload_incomplete: Mutex<std::collections::BTreeSet<String>>,
    disposals: Mutex<HashMap<u64, tokio::sync::watch::Receiver<bool>>>,
}

#[derive(Clone)]
pub struct Kernel(pub Arc<KernelInner>);

impl Kernel {
    pub fn new(lua: Lua, config: serde_json::Value) -> mlua::Result<Self> {
        let check = lua.create_function(|lua, (service, method): (String, String)| {
            let allowed = match service.as_str() {
                "agent" => matches!(
                    method.as_str(),
                    "busy"
                        | "state"
                        | "messages"
                        | "queued"
                        | "interrupted"
                        | "pending_request"
                        | "persist_error"
                        | "abort"
                        | "halt"
                ),
                "session" => matches!(
                    method.as_str(),
                    "switching"
                        | "info"
                        | "available"
                        | "entries"
                        | "path_to"
                        | "leaf"
                        | "entry_id"
                        | "id_of"
                        | "records"
                        | "list"
                        | "children"
                        | "file_changes"
                        | "short_id"
                        | "live_snapshot"
                        // ends an uncommitted operation claim (wakes a duplicate request) after
                        // a failure; the implementation still checks the claim's id
                        | "release_operation"
                ),
                "tools" => !matches!(method.as_str(), "execute" | "command" | "shell_command" | "fs_commit"),
                _ => true,
            };
            if !allowed {
                mare_shared::session_barrier::barrier(lua).check()?;
            }
            Ok(())
        })?;
        let (make_proxy, set_resolver, pinned_view): (Function, Function, Function) =
            lua.load(PRELUDE).set_name("@kernel/prelude").call(check.clone())?;
        // !Send by design (actor model: one thread owns the VM); Arc for Weak back-references.
        #[allow(clippy::arc_with_non_send_sync)]
        let k = Self(Arc::new(KernelInner {
            lua,
            modules: Mutex::new(Modules::default()),
            state: Mutex::new(State {
                next_id: 1,
                policy_events: builtin_event_metadata()
                    .into_keys()
                    .chain(dispatch::policy::POLICY_POINTS.iter().map(|p| (*p).to_owned()))
                    .chain(dispatch::policy::REWRITE_POINTS.iter().map(|p| (*p).to_owned()))
                    .collect(),
                event_metadata: builtin_event_metadata(),
                ..Default::default()
            }),
            config: Mutex::new(config),
            make_proxy,
            barrier_check: check,
            pinned_view,
            reloading: tokio::sync::watch::channel(0).0,
            reload_gate: Arc::new(tokio::sync::Mutex::new(())),
            reload_generation: AtomicU64::new(0),
            policy_epoch: AtomicU64::new(0),
            reload_incomplete: Mutex::new(std::collections::BTreeSet::new()),
            disposals: Mutex::new(HashMap::new()),
        }));
        k.install_searcher()?;
        k.install_globals()?;
        // proxies look up the current provider through this on every access (SPEC §3.2)
        let w = k.weak();
        let wg = k.weak();
        set_resolver.call::<()>((
            k.lua().create_function(move |_, name: String| {
                Ok(Self::from_weak(&w).and_then(|k| k.service(&name)).unwrap_or(Value::Nil))
            })?,
            k.lua().create_function(move |_, (name, method, pinned): (String, Value, Value)| {
                let pinned = (!pinned.is_nil()).then_some(pinned);
                Ok(match (Self::from_weak(&wg), method) {
                    (Some(kernel), Value::String(method)) => kernel.contract_guard(&name, &method.to_str()?, pinned),
                    // a key that is not a string is never a declared method: under a full
                    // contract it is undeclared (false), not "no contract"
                    (Some(kernel), _) => kernel.contract_guard(&name, "", pinned),
                    _ => Value::Nil,
                })
            })?,
            k.lua().create_function(|_, ()| Ok(mare_shared::authority::restricted()))?,
        ))?;
        Ok(k)
    }

    pub fn lua(&self) -> &Lua {
        &self.0.lua
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn weak(&self) -> Weak<KernelInner> {
        Arc::downgrade(&self.0)
    }

    pub fn from_weak(w: &Weak<KernelInner>) -> Option<Self> {
        w.upgrade().map(Kernel)
    }

    pub fn set_config(&self, t: serde_json::Value) {
        *self.0.config.lock().unwrap() = t;
    }

    pub fn config(&self) -> serde_json::Value {
        self.0.config.lock().unwrap().clone()
    }
}

pub struct Ctx {
    pub id: u64,
    pub kernel: Weak<KernelInner>,
}

impl Ctx {
    fn k(&self) -> mlua::Result<Kernel> {
        Kernel::from_weak(&self.kernel).ok_or_else(|| mlua::Error::runtime("kernel is gone"))
    }
}

pub fn lua_serde_check(lua: &Lua) -> mlua::Result<()> {
    let _ = lua.to_value(&serde_json::json!({}))?;
    Ok(())
}
