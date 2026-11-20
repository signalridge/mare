//! Plugin kernel (Cordis-style).
//!
//! * every plugin gets its own `ctx`; everything registered through it is reclaimed on dispose
//! * services: `mare.Service` (a name a definition declares is provided through it only; an
//!   undeclared one may be a raw `ctx:provide`) / `inject = {...}`; one provider per name;
//! * events: `emit` (notify all), `bail` (first non-nil wins), `waterfall` (sequential rewrite)
//! * static dependency resolution at startup (topological sort, cycles are an error)
//! * `/reload [plugin]` disposes and re-applies (plus dependents)

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, Weak};

use mlua::{Function, Lua, LuaSerdeExt, Value};

use crate::lua_env::modules::Modules;

mod bytecode;
mod dispatch;
mod lua_env;
mod plugins;
mod problems;
mod resources;
mod source;

pub use bytecode::{compile_cached, loader_prune, loader_prune_if_due, loader_prune_if_due_at, loader_reset};
pub use dispatch::baseline::{BASELINE_IDLE_TIMEOUT, BASELINE_PAGE_MAX_BYTES};
pub use dispatch::bus::{HostOn, HostVoter};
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
    CallbackChannel, ErrorValue, ProviderReloadGuard, SERVICE_SCHEMA_MAX_BYTES, ServiceCallError,
    allow_provider_reload, internal_error, mark_service_call_committed, release_disposer,
};
pub use dispatch::tap::{
    CursorRecord, EVENT_MAX_BYTES, EventCursor, EventLog, EventLogLimits, HeadlessCursor, HeadlessEvent,
    HeadlessFilter, HeadlessRecord, HeadlessSelection, HeadlessTapHandle, ReliableFilter, SESSION_LOG_CAPACITY,
    SESSION_LOG_MAX_BYTES, SessionTarget, SubscribeCursorOutcome, TAP_BLOCK_LIMIT, TapEvent,
};
pub use dispatch::timing::{SLOW_CALLBACK, timed};
pub use lua_env::cordis_host::test_ctx;
pub use lua_env::modules::set_builtin_modules;
pub use lua_env::watchdog::install_watchdog;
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
    /// Unique per `provide` call, so withdrawal removes only that registration.
    seq: u64,
    value: Value,
    contract: ServiceContract,
    lifetime: tokio_util::sync::CancellationToken,
    exports: Option<std::rc::Rc<dispatch::service_rpc::ServiceExports>>,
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
    origin: String,
    disposed: bool,
    cancel: tokio_util::sync::CancellationToken,
    /// disposers kept for JSON callers of registering service methods, by registration id; the
    /// lock serializes releases of one registration (release, retry, ctx disposal)
    registrations: std::collections::BTreeMap<String, Registration>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    /// service name -> the contract its exports were last derived for and that derivation: a
    /// provider of the same contract (every reload re-provides every service) shares it instead
    /// of compiling its schemas and adapters again (the guards are stateless)
    derived: HashMap<String, (ServiceContract, std::rc::Rc<dispatch::service_rpc::ServiceExports>)>,
    defs: Vec<PluginDef>,
    /// `/reload config`: the definitions [`Kernel::prepare_changed_defs`] replaced, until the
    /// rows are applied — one whose new definition fails runs on its previous one again
    /// (`restored`), and its definition goes back with it
    rows_prior: HashMap<String, PluginDef>,
    /// what every definition read for the current config declares, the ones left out
    /// (`enabled = false`, `plugins.preset`) included ([`Kernel::set_declared`])
    declared: Vec<Declared>,
    /// plugin name -> the `cfg` table its fiber received (the loader's mark_active): a runtime
    /// write of an option declared `apply = "live"`/`"next_op"` updates it in place (SPEC 5.8.2 第 6 条)
    cfgs: HashMap<String, mlua::Table>,
    services: HashMap<String, ServiceEntry>,
    /// Built-in service contracts loaded independently of provider implementations.
    contracts: std::collections::BTreeMap<String, ServiceContract>,
    /// plugin name -> the services it called `ctx:provide` for since its latest apply, declared
    /// or not (refused): kept after a failure, so the host can tell a failed replacement of a
    /// core service (dsh/cordis marks a provider when `ctx.provide` runs)
    provided: HashMap<String, Vec<String>>,
    ctxs: HashMap<u64, CtxState>,
    event_metadata: HashMap<String, PolicyMetadata>,
    /// failures / skips for diagnostics
    problems: Vec<String>,
    /// (plugin, what failed) with a problem line: every handler error is notified (SPEC §3.6
    /// part five); the line keeps the latest one
    handler_errors: std::collections::HashSet<(String, String)>,
    /// JSON callers' registrations whose disposer failed when their owner was disposed:
    /// retried on the next disposal and at shutdown until released
    pending_releases: Vec<(String, Registration)>,
    /// how a JSON caller's ctx answers contract callbacks (`callback.call`), set by its frontend
    callback_channels: HashMap<u64, std::rc::Rc<dyn crate::dispatch::service_rpc::CallbackChannel>>,
    /// the lifetime of each registration whose callbacks cross the wire: cancelled on release
    callback_lifetimes: HashMap<String, tokio_util::sync::CancellationToken>,
}

pub struct KernelInner {
    lua: Lua,
    /// plugin implementation modules (two-layer plugins, SPEC §3.2.1): `<plugin>/lua/` dirs
    /// searched by `require`, and which plugin owns each loaded module (cleared on dispose)
    modules: Mutex<Modules>,
    state: Mutex<State>,
    config: Arc<Mutex<serde_json::Value>>,
    event_log: EventLog,
    baselines: Mutex<dispatch::baseline::BaselineRegistry>,
    /// number of reloads in progress: tool calls wait until it drops to 0 (SPEC §3.6)
    reloading: tokio::sync::watch::Sender<u32>,
    reload_gate: Arc<tokio::sync::Mutex<()>>,
    reload_generation: AtomicU64,
    policy_epoch: AtomicU64,
    reload_incomplete: Mutex<std::collections::BTreeSet<String>>,
    disposals: Mutex<HashMap<u64, tokio::sync::watch::Receiver<Option<Vec<tokio_util::sync::CancellationToken>>>>>,
}

#[derive(Clone)]
pub struct Kernel(pub Arc<KernelInner>);

impl Kernel {
    pub fn new(lua: Lua, config: serde_json::Value) -> mlua::Result<Self> {
        let log = EventLog::new();
        let extra = mare_protocol::headless::extract_public_extra(&config);
        if !extra.is_empty() {
            log.set_public_extra(extra);
        }
        log.set_wire_projector_slot(mare_shared::wire_projection::hook_slot(&lua));
        // !Send by design (actor model: one thread owns the VM); Arc for Weak back-references.
        #[allow(clippy::arc_with_non_send_sync)]
        let k = Self(Arc::new(KernelInner {
            lua,
            modules: Mutex::new(Modules::default()),
            state: Mutex::new(State { next_id: 1, event_metadata: builtin_event_metadata(), ..Default::default() }),
            config: Arc::new(Mutex::new(config.clone())),
            event_log: log,
            baselines: Mutex::new(Default::default()),
            reloading: tokio::sync::watch::channel(0).0,
            reload_gate: Arc::new(tokio::sync::Mutex::new(())),
            reload_generation: AtomicU64::new(0),
            policy_epoch: AtomicU64::new(0),
            reload_incomplete: Mutex::new(std::collections::BTreeSet::new()),
            disposals: Mutex::new(HashMap::new()),
        }));
        k.install_searcher()?;
        k.install_globals()?;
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
        self.0.event_log.set_public_extra(mare_protocol::headless::extract_public_extra(&t));
        *self.0.config.lock().unwrap() = t;
        self.taps_changed();
    }

    pub fn config(&self) -> serde_json::Value {
        self.0.config.lock().unwrap().clone()
    }

    pub fn shared_config(&self) -> Arc<Mutex<serde_json::Value>> {
        self.0.config.clone()
    }
}

pub fn lua_serde_check(lua: &Lua) -> mlua::Result<()> {
    let _ = lua.to_value(&serde_json::json!({}))?;
    Ok(())
}

/// `mare-kernel`-owned persistence artifacts (SPEC §3.6.1, M5 R6).
pub const ARTIFACTS: &[mare_shared::artifact::Artifact] = &[mare_shared::artifact::Artifact {
    id: mare_shared::artifact::ArtifactId::LuacCache,
    root: mare_shared::artifact::Root::Cache,
    pattern: "luac/*.luac",
    sidecars: &["luac/.pruned"],
    owner: "mare-kernel::bytecode",
    format: mare_shared::artifact::Format::Binary,
    version: None,
    write: mare_shared::artifact::WriteKind::Atomic,
    lock: mare_shared::artifact::LockKind::None,
    corrupt: mare_shared::artifact::CorruptPolicy::Discard,
    mode: mare_shared::paths::WriteMode::Private,
    bound: mare_shared::artifact::Bound::WithParent,
    content: mare_shared::artifact::ContentClass::Plain,
}];
