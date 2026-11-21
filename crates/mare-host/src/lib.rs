//! Host: one Lua VM + kernel + primitives + loaded plugins. Frontends (TUI, print, RPC, ACP,
//! child agents) drive a Host through these async methods.

use std::path::PathBuf;
use std::sync::Arc;

use mlua::Table;

use crate::plugins::plugin_failures::PluginFailure;
use crate::ui_wait::UiWaits;
use mare_kernel::Kernel;
use mare_plugin::Mode;
use mare_shared::ui::UiShared;

pub mod agent;
pub mod agent_registry;
mod agent_tree;
mod approvals;
pub mod artifacts;
mod child_params;
mod child_transcript;
mod config;
mod frontend;
pub mod manager;
mod plugins;
pub mod reload;
pub mod session_state;
mod startup;
pub mod ui_shell;
mod ui_wait;
pub mod web_registry;
pub mod workspace;

pub use manager::{
    CloseRetryOutcome, HostManager, ManagerShutdownReport, SessionError, SessionRuntime, SessionShutdownEntry,
};
pub use session_state::{
    AnswererSlot, ConnId, DEFAULT_MAX_INBOUND_HELD, InboundHeld, InboundHeldGuard, PendingPrompt, PendingPromptOutcome,
    PromptRequestCache, SessionPromptReceipts, alloc_conn_id,
};
pub use startup::config_error::ConfigError;
pub use startup::flags::discover_cli_flags;
pub use startup::trust::TrustChoice;
pub use ui_shell::{UiAttachment, UiShellState};
pub use web_registry::{AssetResolve, WebListenerInfo, WebRegistry, WebRouteRequest, WebRouteResponse};
pub use workspace::{WorkspaceId, WorkspaceRegistry, WorkspaceSnapshot, WorkspaceState};

/// Snapshot entry for one loaded session across a multi-host coordinator (`HostManager`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSessionEntry {
    pub session_id: String,
    pub session_epoch: Option<String>,
}

tokio::task_local! {
    static LOADED_SESSIONS: Vec<LoadedSessionEntry>;
}

/// Run `f` with a snapshot of loaded sessions across all managed hosts.
pub async fn scope_loaded_sessions<F: std::future::Future>(entries: Vec<LoadedSessionEntry>, f: F) -> F::Output {
    LOADED_SESSIONS.scope(entries, f).await
}

/// Snapshot of loaded sessions provided by a multi-host coordinator, or `None` for single-host.
pub fn current_loaded_sessions() -> Option<Vec<LoadedSessionEntry>> {
    LOADED_SESSIONS.try_with(Clone::clone).ok()
}

/// What the interactive frontend gets when startup is about to install packages
/// ([`Host::with_ui_first_frame`]): answer `shown` once its input frame is on screen; `progress`
/// then carries the installation's progress lines for the activity area (SPEC §3.3) and closes
/// when installation is over.
pub struct InstallStart {
    pub shown: tokio::sync::oneshot::Sender<()>,
    pub progress: tokio::sync::mpsc::UnboundedReceiver<String>,
}

#[derive(Clone)]
pub struct HostOptions {
    pub cwd: PathBuf,
    pub mode: Mode,
    /// Base/override config. With `load_init`, init.lua runs first and this is merged on top
    /// (CLI flags win); otherwise it is the whole config (child agents, tests).
    pub config: serde_json::Value,
    /// Run `~/.config/mare/init.lua` (+ the trusted project's `.mare/init.lua`) in this VM.
    pub load_init: bool,
    pub project_trusted: bool,
    pub args: serde_json::Value,
    pub no_user_plugins: bool,
}

pub struct Host {
    pub kernel: Kernel,
    pub ui: Arc<UiShared>,
    pub mode: Mode,
    pub cwd: PathBuf,
    /// Workspace identity, trust state, and effective config snapshot (BD-0c).
    pub workspace: WorkspaceState,
    /// Exclusive UI / approval / elicitation answerer lease for this host (BD-0b).
    pub answerer: AnswererSlot,
    /// Per-host bounded inbound peer confirmation hold quota (BD-0b).
    pub inbound_held: InboundHeld,
    /// Per-host prompt idempotency receipt cache & in-flight map (BD-0c).
    pub prompt_receipts: SessionPromptReceipts,
    /// Per-host UI shell cache, attachments, takeover registry, and editor buffer (`C9-4..6b`).
    pub shell: UiShellState,
    /// Monotonic host instance id used for scoping host-level web registrations.
    pub instance_id: u64,
    /// Host-level HTTP/WebSocket route and asset registry (`WEB2`, `WEB3`).
    pub web: std::rc::Rc<WebRegistry>,
    /// Shared cell tracking this host's current `session_id` for `web` registrations.
    web_session_id: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    /// what built the config, for `/reload config`
    reload: ReloadInfo,
    /// Only one config/full reload may mutate the live Lua state at a time.
    reload_gate: Arc<tokio::sync::Mutex<()>>,
    reload_active: std::cell::Cell<bool>,
    /// The failures as they were when the running full reload started ([`Host::failures`]).
    reload_failures: std::cell::RefCell<Option<Vec<PluginFailure>>>,
    /// Plugins of a config-driven reload that is running or was cancelled (mixed state until
    /// retried); a reload that finished takes its plugins off, failed or not.
    reload_pending: std::cell::RefCell<std::collections::BTreeSet<String>>,
    /// Plugins whose last reload finished with a failure: the next config reload retries them
    /// even with unchanged options. Doesn't block requests by itself (SPEC §3.6 part five).
    reload_retry: std::cell::RefCell<std::collections::BTreeSet<String>>,
    reload_epoch: std::cell::Cell<u64>,
    /// A full reload can also fail before/after plugin activation (packages and hooks).
    reload_full_incomplete: std::cell::Cell<bool>,
    /// A slot sync (`plugins.preset` / `enabled` changed) started and has not finished: the next
    /// `/reload config` runs it again even with an unchanged config.
    slot_sync_pending: std::cell::Cell<bool>,
    /// What startup couldn't provide besides plugins (unavailable packages, package hooks,
    /// SPEC §3.3): requests are refused until a full /reload completes (whose own package
    /// failures then block as `reload_full_incomplete`).
    startup_blocked: std::cell::RefCell<Vec<String>>,
    /// Config files and plugin definitions that failed (startup, then the last full /reload).
    /// Together with the defined plugins that aren't active ([`Self::failures`]) they decide what
    /// is blocked, and `mare.plugins.failures()` hands them to Lua (the llm plugin refuses
    /// requests for a model whose provider plugin is among them).
    plugin_failures: std::cell::RefCell<Vec<PluginFailure>>,
    /// a full /reload has completed (the block reason then no longer says "startup")
    reloaded: std::cell::Cell<bool>,
    /// the problems startup reported: a successful full /reload drops them (and the counted
    /// handler errors) — what still fails is reported again by that reload
    startup_problems: std::cell::RefCell<Vec<String>>,
    /// cancelled on shutdown: package operations (git) started by the host stop with it
    cancel: tokio_util::sync::CancellationToken,
    /// cancelled when the active session is switched, closed, or the host shuts down
    session_cancel: std::cell::RefCell<tokio_util::sync::CancellationToken>,
    /// open `mare.ui.select/input/confirm` waits, so a sub-agent's approval dialog never replaces
    /// a dialog that is already open (the TUI shows one modal at a time)
    waits: std::rc::Rc<UiWaits>,
}

#[derive(Clone)]
struct ReloadInfo {
    load_init: bool,
    no_user_plugins: bool,
    cli: serde_json::Value,
}

impl Host {
    /// Synchronize the Lua `NetOriginSource` with the kernel's current session identity so
    /// subsequent `approver(lua)` captures freeze the origin (LZ201).
    pub fn sync_net_origin(&self) {
        let (session_id, session_epoch) = self.kernel.event_log().session_identity();
        mare_binding::netauth::set_origin_source(self.lua(), session_id, session_epoch);
    }
    pub fn lua(&self) -> &mlua::Lua {
        self.kernel.lua()
    }

    /// Working directory of this host.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Canonical project resource root for this host's workspace.
    pub fn workspace_root(&self) -> PathBuf {
        let rr = mare_shared::project::resource_root(&self.cwd);
        let subject = mare_shared::project::trust_subject(&rr);
        dunce::canonicalize(subject).unwrap_or_else(|_| subject.to_path_buf())
    }

    /// Whether project-level resources in this workspace are trusted for this host.
    pub fn is_project_trusted(&self) -> bool {
        self.workspace.is_trusted()
    }

    /// Directories in this host's workspace (`mare.workspace.dirs()`).
    pub fn workspace_dirs(&self) -> mlua::Result<Vec<String>> {
        let mare: Table = self.lua().globals().get("mare")?;
        let ws: Table = mare.get("workspace")?;
        let dirs: mlua::Function = ws.get("dirs")?;
        dirs.call(())
    }

    /// Current effective host config JSON.
    pub fn config(&self) -> serde_json::Value {
        self.kernel.config()
    }

    /// Whether the host started with `--no-user-plugins` / `--clean`.
    pub fn no_user_plugins(&self) -> bool {
        self.reload.no_user_plugins
    }

    /// Shared extension CLI flag store.
    pub fn flags(&self) -> mare_shared::flags::FlagStore {
        mare_shared::flags::FlagStore::of(self.lua())
    }

    pub fn service_table(&self, name: &str) -> Option<Table> {
        ui_wait::service_table_for_kernel(&self.kernel, name)
    }

    /// The `session:info()` table of the currently loaded session, if any.
    pub fn session_info(&self) -> mlua::Result<Option<Table>> {
        startup::session_info_for_kernel(&self.kernel)
    }

    /// Asynchronously emit a `ui/print` observation event.
    pub fn spawn_ui_print(&self, text: &str) {
        self.spawn_ui_print_node(text, None);
    }

    /// Asynchronously emit a `ui/print` observation event with an optional wire `Node`.
    pub fn spawn_ui_print_node(&self, text: &str, node: Option<serde_json::Value>) {
        let payload = ui_wait::ui_print_payload_with_node(text, node);
        let kernel = self.kernel.clone();
        tokio::task::spawn_local(async move {
            kernel.emit_json("ui/print", payload).await;
        });
    }

    /// Synchronize declarative `web = { dir }` assets from active plugins and packages (`WEB3`).
    pub fn sync_web_assets(&self) {
        self.web.sync_declarative_assets(
            self.instance_id,
            self.web_session_id.clone(),
            &self.kernel,
            &self.kernel.config(),
        );
    }

    /// Update the live session ID attributed to this host's web registrations.
    pub fn set_web_session_id(&self, sid: Option<String>) {
        *self.web_session_id.borrow_mut() = sid;
    }

    /// Root host cancellation token, cancelled when the host shuts down.
    pub fn cancel_token(&self) -> &tokio_util::sync::CancellationToken {
        &self.cancel
    }

    /// Cancellation token for the currently active session (cancelled on switch, close, or shutdown).
    pub fn session_cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.session_cancel.borrow().clone()
    }

    /// Cancel the current session token and install a fresh child token for the next session.
    pub fn rotate_session_cancel(&self) {
        let next = self.cancel.child_token();
        let prev = std::mem::replace(&mut *self.session_cancel.borrow_mut(), next);
        prev.cancel();
    }

    /// Cooperative shutdown grace period (`shutdown_grace_ms`, default 4000 ms).
    pub fn shutdown_grace(&self) -> std::time::Duration {
        let ms = self.config().get("shutdown_grace_ms").and_then(|v| v.as_u64()).unwrap_or(4000);
        std::time::Duration::from_millis(ms)
    }

    pub fn load_init(&self) -> bool {
        self.reload.load_init
    }
}

/// Outcome of [`Host::shutdown_report`]: any cooperative tasks or process trees whose stop
/// could not be confirmed are reported rather than claimed cleaned up.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    pub unconfirmed_tasks: Vec<&'static str>,
    pub unconfirmed_trees: Vec<u32>,
}

impl ShutdownReport {
    pub fn stop_unconfirmed(&self) -> bool {
        !self.unconfirmed_tasks.is_empty() || !self.unconfirmed_trees.is_empty()
    }
}
