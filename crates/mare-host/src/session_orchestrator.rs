//! Session orchestrator and per-session runtime management.
//!
//! One orchestrator, two capacities:
//! - [`Capacity::Multi`]: each opened session owns an isolated [`SessionRuntime`] backed by its
//!   own `Arc<Host>` (Lua VM, `Kernel`, `EventLog`, `AnswererSlot`, `InboundHeld`,
//!   `SessionPromptReceipts`), running on the single-threaded Tokio `LocalSet`.
//! - [`Capacity::Single`]: a standalone or attached `Host` (holding only `std::sync::Weak<Host>`
//!   so there is never a `Host -> SessionOrchestrator -> SessionRuntime -> Host` strong cycle).
//!
//! Connection-specific concerns (option cloning, pre-`app/ready` capability binding, subscription
//! state, selector resolution via `session.list`) are injected through [`OrchestratorExt`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Weak as ArcWeak};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

mod caller;
mod close_retry;
mod host_methods;
mod lifecycle;
mod ops;
mod receipts;
mod register;
mod registry;
mod runtime;

pub use caller::{CallerIdentity, NoopOrchestratorExt, OrchestratorCaller, OrchestratorError, OrchestratorExt};
pub use close_retry::{CloseRetryOutcome, close_until_confirmed, close_with_retry};
#[cfg(test)]
pub(crate) use host_methods::host_session_info_field;
pub(crate) use host_methods::{register_session_host_methods, register_workspace_host_methods};
pub use lifecycle::{SingleCloseMatch, canonical_dir, match_single_close_selector};
use receipts::{InFlightReceipt, ReceiptKey, SessionOpReceipts};
use runtime::{ClosingEntry, LoadTracker};
pub use runtime::{
    ManagerShutdownReport, SessionError, SessionRuntime, SessionShutdownEntry, teardown_closed_host_lua,
};

use crate::{Host, WebRegistry, WorkspaceRegistry};

type ConfigTask = Box<dyn FnOnce(Arc<Host>) -> Pin<Box<dyn Future<Output = ()>>>>;

/// Upper bound on automatic `begin_close` confirmation retries once stop is unconfirmed.
pub const DEFAULT_CLOSE_MAX_RETRIES: usize = 16;
/// Delay between `begin_close` retry polls once stop is unconfirmed.
pub const DEFAULT_CLOSE_RETRY_BACKOFF: Duration = Duration::from_millis(50);
/// Maximum number of `request_id` operation receipts retained per orchestrator.
pub const SESSION_OP_RECEIPT_CAPACITY: usize = 256;

/// Runtime capacity of a [`SessionOrchestrator`].
#[derive(Clone)]
pub enum Capacity {
    /// Standalone or attached single-host process; holds only a weak reference to avoid cycles.
    Single(ArcWeak<Host>),
    /// Multi-runtime coordinator (managed RPC, ACP) where each session owns its own `Host` VM.
    Multi,
}

type RekeyHook = Box<dyn Fn(&str, &str, &Rc<SessionRuntime>)>;

/// Unified session orchestrator supporting both [`Capacity::Single`] and [`Capacity::Multi`].
pub struct SessionOrchestrator {
    self_weak: Weak<Self>,
    capacity: Capacity,
    sessions: RefCell<HashMap<String, Rc<SessionRuntime>>>,
    closing: RefCell<HashMap<String, ClosingEntry>>,
    loading: RefCell<HashSet<String>>,
    /// Session IDs reserved by in-flight `kernel.begin_session_switch` handles (`sid -> host.instance_id`).
    reserved: RefCell<HashMap<String, u64>>,
    shutting_down: Cell<bool>,
    shutdown_cancel: CancellationToken,
    in_flight_shutdown: RefCell<Option<watch::Receiver<Option<ManagerShutdownReport>>>>,
    load_tracker: Rc<LoadTracker>,
    workspaces: WorkspaceRegistry,
    web: Rc<WebRegistry>,
    next_handle_id: Cell<u64>,
    rekey_hooks: RefCell<Vec<(u64, RekeyHook)>>,
    project_cwd: RefCell<Option<PathBuf>>,
    op_receipts: RefCell<SessionOpReceipts>,
    in_flight_receipts: RefCell<HashMap<ReceiptKey, InFlightReceipt>>,
    ext: RefCell<Rc<dyn OrchestratorExt>>,
    ext_layers: RefCell<Vec<(u64, Rc<dyn OrchestratorExt>)>>,
}

#[cfg(test)]
mod tests;
