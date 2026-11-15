//! MCP client handler (roots, elicitation, list-changed, progress, and logging notifications)
//! and `mcp.log` writer.

// roots and logging are SEP-2577-deprecated in rmcp but still what servers speak today
#![allow(deprecated)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use rmcp::ClientHandler;
use rmcp::ErrorData as McpError;
use rmcp::model::{
    ClientCapabilities, ClientConfig, ElicitRequestParams, ElicitResult, Implementation, ListRootsResult,
    LoggingMessageNotificationParam, ProgressNotificationParam, Root,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient, RunningService};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use mare_shared::redact::redact_str;

/// list_changed notifications are coalesced over this window (SPEC §5.2.1, after Cursor).
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(300);
/// `mcp.log` moves to `mcp.log.1` past this size (pi `mcp.log`).
const LOG_MAX: u64 = 5 * 1024 * 1024;
/// How long an elicitation may wait for the user.
const ELICIT_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) type Service = RunningService<RoleClient, Handler>;

/// Events for the Lua plugin (`client:next_event()`).
#[derive(Debug)]
pub(crate) enum Event {
    ToolsChanged,
    PromptsChanged,
    ResourcesChanged,
    Reconnected,
    Elicit { id: u64, params: serde_json::Value, cancel: CancellationToken },
}

// ---- mcp.log ------------------------------------------------------------------------------

static LOG_LOCK: StdMutex<()> = StdMutex::new(());

pub(crate) fn log_path() -> PathBuf {
    mare_shared::paths::state_dir().join("mcp.log")
}

/// Append `<time> [<server>] <level>: <message>` (redacted) to `<state>/mcp.log`.
pub(crate) fn mcp_log(server: &str, level: &str, msg: &str) {
    use std::io::Write;
    let _g = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(&path).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    if let Ok(mut f) = o.open(&path) {
        let _ = writeln!(f, "{secs} [{server}] {level}: {}", redact_str(msg));
    }
}

// ---- the client handler -------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct Handler {
    pub(super) server: Arc<str>,
    pub(super) tx: mpsc::UnboundedSender<Event>,
    pub(super) pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    pub(super) next_id: Arc<AtomicU64>,
    pub(super) roots: Arc<Vec<Root>>,
    /// per kind (tools, prompts, resources): bumped on every notification; the debounce task
    /// fires only when no newer one arrived meanwhile
    pub(super) gens: Arc<[AtomicU64; 3]>,
    pub(super) dispatch_gate: Arc<Mutex<()>>,
    pub(super) progress: broadcast::Sender<super::conn::ProgressUpdate>,
    pub(super) human_waits: crate::human_wait::HumanWaits,
    #[cfg(test)]
    pub(super) notification_seen: Option<mpsc::UnboundedSender<()>>,
    #[cfg(test)]
    pub(super) progress_seen: Option<mpsc::UnboundedSender<rmcp::model::ProgressToken>>,
}

fn client_config() -> ClientConfig {
    // roots (the workspace) and form elicitation; sampling is out of scope (SPEC §5.2.1)
    let caps: ClientCapabilities =
        serde_json::from_value(serde_json::json!({ "roots": {}, "elicitation": { "form": {} } })).unwrap_or_default();
    ClientConfig::new(caps, Implementation::new("mare", env!("CARGO_PKG_VERSION")))
}

impl Handler {
    fn debounced(&self, kind: usize) {
        let g = self.gens[kind].fetch_add(1, Ordering::SeqCst) + 1;
        let gens = self.gens.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(DEBOUNCE).await;
            if gens[kind].load(Ordering::SeqCst) == g {
                let _ = tx.send(match kind {
                    0 => Event::ToolsChanged,
                    1 => Event::PromptsChanged,
                    _ => Event::ResourcesChanged,
                });
            }
        });
    }
}

// Remove the pending answer even when rmcp drops the request handler during teardown.
struct PendingElicitation {
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    id: u64,
}

impl Drop for PendingElicitation {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        client_config()
    }

    async fn list_roots(&self, _context: RequestContext<RoleClient>) -> Result<ListRootsResult, McpError> {
        Ok(ListRootsResult::new(self.roots.as_ref().clone()))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        let _wait = self.human_waits.enter();
        let cancelled = context.ct.child_token();
        let _cancel = cancelled.clone().drop_guard();
        let cancel = || serde_json::from_value::<ElicitResult>(serde_json::json!({ "action": "cancel" }));
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let _pending = PendingElicitation { pending: self.pending.clone(), id };
        let params = serde_json::to_value(&request).unwrap_or_default();
        if self.tx.send(Event::Elicit { id, params, cancel: cancelled.clone() }).is_err() {
            return cancel().map_err(|e| McpError::internal_error(e.to_string(), None));
        }
        let answer = tokio::select! {
            result = tokio::time::timeout(ELICIT_TIMEOUT, rx) => result,
            _ = cancelled.cancelled() => return cancel().map_err(|e| McpError::internal_error(e.to_string(), None)),
        };
        match answer {
            Ok(Ok(v)) => serde_json::from_value::<ElicitResult>(v)
                .or_else(|_| cancel())
                .map_err(|e| McpError::internal_error(e.to_string(), None)),
            _ => cancel().map_err(|e| McpError::internal_error(e.to_string(), None)),
        }
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        #[cfg(test)]
        if let Some(seen) = &self.notification_seen {
            let _ = seen.send(());
        }
        // Serialize notification invalidation with the final generation check and enqueue.
        let _gate = self.dispatch_gate.lock().await;
        self.debounced(0);
    }
    async fn on_progress(&self, params: ProgressNotificationParam, _context: NotificationContext<RoleClient>) {
        let token = params.progress_token;
        let _ = self.progress.send(super::conn::ProgressUpdate {
            token: token.clone(),
            progress: params.progress,
            total: params.total,
            message: params.message,
        });
        #[cfg(test)]
        if let Some(seen) = &self.progress_seen {
            let _ = seen.send(token);
        }
    }
    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.debounced(1);
    }
    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.debounced(2);
    }
    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let v = serde_json::to_value(&params).unwrap_or_default();
        let level = v.get("level").and_then(|l| l.as_str()).unwrap_or("info").to_string();
        let logger = v.get("logger").and_then(|l| l.as_str()).map(|l| format!("{l}: ")).unwrap_or_default();
        let data = match v.get("data") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(d) => d.to_string(),
            None => String::new(),
        };
        mcp_log(&self.server, &level, &format!("{logger}{data}"));
    }
}
