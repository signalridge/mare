//! Workspace identity and trust/config state.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use anyhow::Result;

use crate::Host;

type SiblingTrustSync = Rc<dyn Fn(bool, bool) -> Pin<Box<dyn Future<Output = Result<()>>>>>;

/// Canonical workspace identity.
/// `env_id` is always `"local"` in single-machine deployments.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceId {
    pub env_id: &'static str,
    pub cwd: PathBuf,
}

impl WorkspaceId {
    pub const LOCAL_ENV_ID: &'static str = "local";

    /// Build a canonical local [`WorkspaceId`] by resolving symlinks, lexical `.` / `..`,
    /// and platform case-folding (Windows & Linux WSL `/mnt/<drive>`).
    pub fn local(cwd: impl AsRef<Path>) -> std::io::Result<Self> {
        let canonical = mare_shared::paths::normalize_workspace_path(cwd.as_ref())?;
        Ok(Self { env_id: Self::LOCAL_ENV_ID, cwd: canonical })
    }
}

/// Resolve project trust for a workspace session (shared by RPC and ACP):
/// - `--clean` (`no_user_plugins == true`) forces untrusted everywhere;
/// - CLI `--no-trust` (`anchor_cli_trust == Some(false)`) forces untrusted everywhere;
/// - CLI `--trust` (`anchor_cli_trust == Some(true)`) applies only to the launch workspace
///   (`same_ws == true`) and never extends to sibling workspaces;
/// - otherwise consults saved trust via [`mare_config::trust::lookup_checked`], falling back to
///   `anchor_startup_trusted` for the launch workspace and `false` for other workspaces;
/// - fails closed (`false`) if `trust.json` is corrupt.
pub fn resolve_workspace_trust(
    target_cwd: &Path,
    same_ws: bool,
    anchor_startup_trusted: bool,
    anchor_cli_trust: Option<bool>,
    no_user_plugins: bool,
) -> bool {
    if no_user_plugins || anchor_cli_trust == Some(false) {
        return false;
    }
    if same_ws && let Some(cli_trust) = anchor_cli_trust {
        return cli_trust;
    }
    match mare_config::trust::lookup_checked(target_cwd) {
        Ok(Some(saved)) => saved,
        Ok(None) => {
            if same_ws {
                anchor_startup_trusted
            } else {
                false
            }
        }
        Err(err) => {
            tracing::warn!(cwd = %target_cwd.display(), "failing closed on corrupt trust file: {err:#}");
            false
        }
    }
}

/// Synchronize `mare.args` trust fields (`trust`, `trust_source`, `trust_pending`) for a
/// workspace session hosted at `target_cwd`.
///
/// Mirrors [`resolve_workspace_trust`] so CLI `--no-trust` applies everywhere, CLI `--trust`
/// applies only when `same_ws` is true, and undecided workspaces retain `trust_source` /
/// `trust_pending` for `trust_default` and `trust/resolve` plugins.
pub fn sync_workspace_trust_args(
    args: &mut serde_json::Value,
    target_cwd: &Path,
    same_ws: bool,
    trusted: bool,
    cli_trust: Option<bool>,
    plugins_enabled: bool,
) {
    if !args.is_object() {
        *args = serde_json::json!({});
    }
    let Some(map) = args.as_object_mut() else { return };
    if cli_trust == Some(false) {
        map.insert("trust".into(), serde_json::Value::String("untrusted".into()));
        map.insert("trust_source".into(), serde_json::Value::String("cli".into()));
        map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        return;
    }
    if same_ws && cli_trust == Some(true) && plugins_enabled {
        map.insert("trust".into(), serde_json::Value::String(if trusted { "trusted" } else { "untrusted" }.into()));
        map.insert("trust_source".into(), serde_json::Value::String("cli".into()));
        map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        return;
    }
    if trusted {
        let existing_source = map.get("trust_source").and_then(|v| v.as_str()).map(str::to_owned);
        let source = if same_ws && matches!(existing_source.as_deref(), Some("default" | "saved")) {
            existing_source.unwrap()
        } else if matches!(mare_config::trust::lookup_checked(target_cwd), Ok(Some(true))) {
            "saved".to_string()
        } else if same_ws {
            "default".to_string()
        } else {
            "saved".to_string()
        };
        map.insert("trust".into(), serde_json::Value::String("trusted".into()));
        map.insert("trust_source".into(), serde_json::Value::String(source));
        map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        return;
    }
    if !plugins_enabled {
        map.insert("trust".into(), serde_json::Value::String("untrusted".into()));
        map.insert("trust_source".into(), serde_json::Value::String("none".into()));
        map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        return;
    }
    match mare_config::trust::lookup_checked(target_cwd) {
        Ok(Some(false)) => {
            map.insert("trust".into(), serde_json::Value::String("untrusted".into()));
            map.insert("trust_source".into(), serde_json::Value::String("saved".into()));
            map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        }
        Ok(Some(true)) | Err(_) => {
            map.insert("trust".into(), serde_json::Value::String("untrusted".into()));
            map.insert("trust_source".into(), serde_json::Value::String("none".into()));
            map.insert("trust_pending".into(), serde_json::Value::Bool(false));
        }
        Ok(None) => {
            let existing_source = map.get("trust_source").and_then(|v| v.as_str());
            if same_ws && matches!(existing_source, Some("undecided" | "pending")) {
                let pending =
                    map.get("trust_pending").and_then(|v| v.as_bool()).unwrap_or(existing_source == Some("pending"));
                map.insert("trust".into(), serde_json::Value::String("undecided".into()));
                map.insert("trust_pending".into(), serde_json::Value::Bool(pending));
            } else if !mare_config::trust::protected_resources(target_cwd).is_empty() {
                map.insert("trust".into(), serde_json::Value::String("undecided".into()));
                map.insert("trust_source".into(), serde_json::Value::String("undecided".into()));
                map.insert("trust_pending".into(), serde_json::Value::Bool(false));
            } else {
                map.insert("trust".into(), serde_json::Value::String("untrusted".into()));
                map.insert("trust_source".into(), serde_json::Value::String("none".into()));
                map.insert("trust_pending".into(), serde_json::Value::Bool(false));
            }
        }
    }
}

/// Per-workspace trust and effective config snapshot held by a [`crate::Host`] (and shared by
/// `WorkspaceRegistry`).
pub struct WorkspaceState {
    pub id: WorkspaceId,
    pub root: PathBuf,
    pub trusted: Cell<bool>,
    pub session_only: Cell<bool>,
    pub config_snapshot: RefCell<serde_json::Value>,
    pub baseline_config: RefCell<serde_json::Value>,
    sibling_sync: RefCell<Option<SiblingTrustSync>>,
}

impl WorkspaceState {
    pub fn new(cwd: PathBuf, trusted: bool, config_snapshot: serde_json::Value) -> std::io::Result<Self> {
        let id = WorkspaceId::local(&cwd)?;
        let root = id.cwd.clone();
        Ok(Self {
            id,
            root,
            trusted: Cell::new(trusted),
            session_only: Cell::new(false),
            baseline_config: RefCell::new(config_snapshot.clone()),
            config_snapshot: RefCell::new(config_snapshot),
            sibling_sync: RefCell::new(None),
        })
    }

    pub(crate) fn set_sibling_sync(&self, sync: SiblingTrustSync) {
        *self.sibling_sync.borrow_mut() = Some(sync);
    }

    pub(crate) async fn sync_siblings(&self, trusted: bool, saved: bool) -> Result<()> {
        let sync = self.sibling_sync.borrow().clone();
        if let Some(sync) = sync {
            sync(trusted, saved).await?;
        }
        Ok(())
    }

    pub fn id(&self) -> &WorkspaceId {
        &self.id
    }

    pub fn is_trusted(&self) -> bool {
        self.trusted.get()
    }

    pub fn set_trusted(&self, trusted: bool) {
        self.trusted.set(trusted);
    }

    pub fn is_session_only(&self) -> bool {
        self.session_only.get()
    }

    pub fn set_session_only(&self, session_only: bool) {
        self.session_only.set(session_only);
    }

    pub fn update_config(&self, config: serde_json::Value) {
        if !self.is_session_only() {
            *self.baseline_config.borrow_mut() = config.clone();
        }
        *self.config_snapshot.borrow_mut() = config;
    }

    pub fn trust_decision(&self) -> Option<bool> {
        mare_config::trust::decision(&self.id.cwd)
    }

    pub fn save_trust(&self, trusted: bool) -> Result<()> {
        mare_config::trust::set(&self.id.cwd, trusted)
    }

    pub async fn save_trust_async(&self, trusted: bool) -> Result<()> {
        let cwd = self.id.cwd.clone();
        tokio::task::spawn_blocking(move || mare_config::trust::set(&cwd, trusted))
            .await
            .map_err(|e| anyhow::anyhow!("trust persistence task failed: {e}"))?
    }

    pub fn summarize_resources(&self) -> Vec<(&'static str, usize)> {
        mare_config::trust::summarize(&self.id.cwd)
    }
}

/// Snapshot of a loaded workspace tracked by [`WorkspaceRegistry`].
#[derive(Clone, Debug)]
pub struct WorkspaceSnapshot {
    pub id: WorkspaceId,
    pub root: PathBuf,
    pub trusted: bool,
    pub config_snapshot: serde_json::Value,
    pub session_ids: Vec<String>,
}

struct WorkspaceEntry {
    root: PathBuf,
    trusted_override: Option<bool>,
    sessions: BTreeMap<String, Weak<Host>>,
}

impl WorkspaceEntry {
    fn prune(&mut self) {
        self.sessions.retain(|_, w| w.strong_count() > 0);
    }

    fn snapshot(&mut self, id: &WorkspaceId) -> Option<WorkspaceSnapshot> {
        self.prune();
        let live: Vec<(&String, Arc<Host>)> =
            self.sessions.iter().filter_map(|(sid, w)| w.upgrade().map(|h| (sid, h))).collect();
        let (trusted, config_snapshot) = if let Some((_, host)) =
            live.iter().find(|(_, h)| !h.workspace.is_session_only() && !h.is_pending_session_trust_revoke())
        {
            (
                self.trusted_override.unwrap_or_else(|| host.workspace.is_trusted()),
                host.workspace.config_snapshot.borrow().clone(),
            )
        } else {
            let (_, first) = live.first()?;
            (self.trusted_override.unwrap_or(false), first.workspace.baseline_config.borrow().clone())
        };
        let session_ids = live.into_iter().map(|(sid, _)| sid.clone()).collect();
        Some(WorkspaceSnapshot { id: id.clone(), root: self.root.clone(), trusted, config_snapshot, session_ids })
    }
}

/// Multi-session registry indexing active sessions by canonical [`WorkspaceId`].
///
/// Sessions opened in the same canonical workspace (including via symlinks) share trust updates
/// without affecting sessions in other workspaces.
#[derive(Default)]
pub struct WorkspaceRegistry {
    entries: Rc<RefCell<HashMap<WorkspaceId, WorkspaceEntry>>>,
}

impl WorkspaceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_empty(entries: &mut HashMap<WorkspaceId, WorkspaceEntry>) {
        entries.retain(|_, entry| {
            entry.prune();
            !entry.sessions.is_empty()
        });
    }

    /// Active workspace-level trust override, if any live session is attached to `workspace_id`.
    pub fn trusted_override(&self, workspace_id: &WorkspaceId) -> Option<bool> {
        let mut entries = self.entries.borrow_mut();
        Self::prune_empty(&mut entries);
        entries.get(workspace_id).and_then(|e| e.trusted_override)
    }

    /// Whether `session_id` is currently attached to canonical `workspace_id`.
    pub fn contains_session(&self, workspace_id: &WorkspaceId, session_id: &str) -> bool {
        let mut entries = self.entries.borrow_mut();
        Self::prune_empty(&mut entries);
        entries
            .get(workspace_id)
            .and_then(|entry| entry.sessions.get(session_id))
            .is_some_and(|weak| weak.strong_count() > 0)
    }

    /// Attach a loaded session `Host` to its canonical workspace entry, returning any active
    /// trust override set on that workspace so the caller can synchronize runtime policy.
    pub fn attach(&self, session_id: &str, host: &Arc<Host>) -> Option<bool> {
        let ws_id = host.workspace.id().clone();
        let override_trust = {
            let mut entries = self.entries.borrow_mut();
            let entry = entries.entry(ws_id.clone()).or_insert_with(|| WorkspaceEntry {
                root: ws_id.cwd.clone(),
                trusted_override: None,
                sessions: BTreeMap::new(),
            });
            entry.prune();
            entry.sessions.insert(session_id.to_string(), Arc::downgrade(host));
            entry.trusted_override
        };
        let entries_weak = Rc::downgrade(&self.entries);
        let self_weak = Arc::downgrade(host);
        host.workspace.set_sibling_sync(Rc::new(move |trusted, saved| {
            let entries_weak = entries_weak.clone();
            let ws_key = ws_id.clone();
            let self_weak = self_weak.clone();
            Box::pin(async move {
                let Some(entries_rc) = entries_weak.upgrade() else { return Ok(()) };
                let siblings: Vec<Arc<Host>> = {
                    let mut entries = entries_rc.borrow_mut();
                    Self::prune_empty(&mut entries);
                    let Some(entry) = entries.get_mut(&ws_key) else { return Ok(()) };
                    entry.trusted_override = Some(trusted);
                    entry
                        .sessions
                        .values()
                        .filter_map(Weak::upgrade)
                        .filter(|h| !std::ptr::eq(Arc::as_ptr(h), self_weak.as_ptr()))
                        .collect()
                };
                let mut failure = None;
                for sibling in siblings {
                    if let Err(error) = sibling.apply_trust(trusted, mare_shared::WORKSPACE_TRUST_SOURCE, saved).await
                        && failure.is_none()
                    {
                        failure = Some(error);
                    }
                }
                match failure {
                    Some(error) => Err(error),
                    None => Ok(()),
                }
            })
        }));
        override_trust
    }

    /// Detach `session_id` from `workspace_id`, removing the entry once no live sessions remain.
    pub fn detach(&self, workspace_id: &WorkspaceId, session_id: &str) {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(workspace_id) else { return };
        entry.sessions.remove(session_id);
        entry.prune();
        if entry.sessions.is_empty() {
            entries.remove(workspace_id);
        }
    }

    /// Return a live snapshot for `workspace_id`, if at least one session is loaded there.
    pub fn get(&self, workspace_id: &WorkspaceId) -> Option<WorkspaceSnapshot> {
        let mut entries = self.entries.borrow_mut();
        let entry = entries.get_mut(workspace_id)?;
        let snap = entry.snapshot(workspace_id);
        if snap.is_none() {
            entries.remove(workspace_id);
        }
        snap
    }

    /// Snapshot all currently loaded workspaces sorted by canonical `cwd`.
    pub fn list(&self) -> Vec<WorkspaceSnapshot> {
        let mut entries = self.entries.borrow_mut();
        Self::prune_empty(&mut entries);
        let mut out: Vec<WorkspaceSnapshot> = entries.iter_mut().filter_map(|(id, e)| e.snapshot(id)).collect();
        out.sort_by(|a, b| a.id.cwd.cmp(&b.id.cwd));
        out
    }

    /// Number of workspaces with at least one active session.
    pub fn len(&self) -> usize {
        let mut entries = self.entries.borrow_mut();
        Self::prune_empty(&mut entries);
        entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Update trust for every active session in `workspace_id`, propagating to Lua runtime
    /// (`mare.trusted`, project plugins/config, and `permissions` sandbox) and optionally
    /// persisting via `mare_config::trust::set`. Persistence runs before mutating in-memory
    /// overrides so write failures leave state consistent. Returns `Ok(true)` if the workspace is
    /// loaded, `Ok(false)` otherwise.
    pub async fn set_trust(&self, workspace_id: &WorkspaceId, trusted: bool, persist: bool) -> Result<bool> {
        self.set_trust_with_persist(workspace_id, trusted, persist, |cwd, trusted| async move {
            tokio::task::spawn_blocking(move || mare_config::trust::set(&cwd, trusted))
                .await
                .map_err(|e| anyhow::anyhow!("trust persistence task failed: {e}"))?
        })
        .await
    }

    pub(crate) async fn set_trust_with_persist<F, Fut>(
        &self,
        workspace_id: &WorkspaceId,
        trusted: bool,
        persist: bool,
        persist_fn: F,
    ) -> Result<bool>
    where
        F: FnOnce(PathBuf, bool) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let has_live = {
            let mut entries = self.entries.borrow_mut();
            Self::prune_empty(&mut entries);
            entries.contains_key(workspace_id)
        };
        if !has_live {
            return Ok(false);
        }
        if persist {
            persist_fn(workspace_id.cwd.clone(), trusted).await?;
        }
        let hosts: Vec<Arc<Host>> = {
            let mut entries = self.entries.borrow_mut();
            Self::prune_empty(&mut entries);
            let Some(entry) = entries.get_mut(workspace_id) else {
                return Ok(false);
            };
            entry.trusted_override = Some(trusted);
            entry.sessions.values().filter_map(Weak::upgrade).collect()
        };
        if hosts.is_empty() {
            return Ok(false);
        }
        let mut failure = None;
        for host in hosts {
            if let Err(error) = host.apply_trust(trusted, mare_shared::WORKSPACE_TRUST_SOURCE, persist).await
                && failure.is_none()
            {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TempDir;

    #[test]
    fn workspace_id_always_uses_local_env_id_and_canonicalizes_cwd() {
        let dir = TempDir::new("mare-ws-test");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let id_real = WorkspaceId::local(&real).unwrap();
            let id_link = WorkspaceId::local(&link).unwrap();
            assert_eq!(id_real.env_id, "local");
            assert_eq!(id_real, id_link, "symlink and target must resolve to the same WorkspaceId");
        }

        #[cfg(not(unix))]
        {
            let id = WorkspaceId::local(&real).unwrap();
            assert_eq!(id.env_id, "local");
        }

        // Nonexistent child path resolves its existing symlinked ancestors without panicking.
        let missing = dir.path().join("does-not-exist-yet");
        let id_missing = WorkspaceId::local(&missing).unwrap();
        assert_eq!(id_missing.env_id, "local");
        assert_eq!(
            id_missing.cwd,
            mare_shared::paths::normalize_workspace_path(dir.path()).unwrap().join("does-not-exist-yet")
        );
    }

    #[test]
    fn workspace_state_tracks_trust_and_config_snapshot() {
        let dir = TempDir::new("mare-ws-test");
        let ws = WorkspaceState::new(dir.path().to_path_buf(), false, serde_json::json!({"a": 1})).unwrap();
        assert_eq!(ws.id().env_id, "local");
        assert!(!ws.is_trusted());
        ws.set_trusted(true);
        assert!(ws.is_trusted());
        ws.update_config(serde_json::json!({"a": 2}));
        assert_eq!(*ws.config_snapshot.borrow(), serde_json::json!({"a": 2}));
    }

    #[tokio::test]
    async fn unloaded_workspace_set_trust_returns_false_without_polluting_state() {
        let dir = TempDir::new("mare-ws-test");
        let ws_id = WorkspaceId::local(dir.path()).unwrap();
        let reg = WorkspaceRegistry::new();
        assert!(!reg.set_trust(&ws_id, true, false).await.unwrap());
        assert!(reg.is_empty());
        assert!(reg.trusted_override(&ws_id).is_none());
    }

    #[test]
    fn resolve_workspace_trust_honors_cli_flags_and_workspace_scope() {
        let dir = TempDir::new("mare-ws-test");
        let sibling = TempDir::new("mare-ws-test");
        // `--clean` (`no_user_plugins = true`) forces untrusted everywhere, even with `--trust` or startup trust.
        assert!(!resolve_workspace_trust(dir.path(), true, true, Some(true), true));
        assert!(!resolve_workspace_trust(sibling.path(), false, true, None, true));
        // `--no-trust` forces untrusted everywhere, even on the launch workspace.
        assert!(!resolve_workspace_trust(dir.path(), true, true, Some(false), false));
        assert!(!resolve_workspace_trust(sibling.path(), false, true, Some(false), false));
        // `--trust` applies only to the launch workspace, never to siblings.
        assert!(resolve_workspace_trust(dir.path(), true, false, Some(true), false));
        assert!(!resolve_workspace_trust(sibling.path(), false, true, Some(true), false));
        // Without CLI flags or saved decision, launch workspace falls back to startup trust; siblings default false.
        assert!(resolve_workspace_trust(dir.path(), true, true, None, false));
        assert!(!resolve_workspace_trust(dir.path(), true, false, None, false));
        assert!(!resolve_workspace_trust(sibling.path(), false, true, None, false));
    }

    #[test]
    fn sync_workspace_trust_args_scopes_cli_and_preserves_undecided_sources() {
        let dir = TempDir::new("mare-ws-test");
        let sibling = TempDir::new("mare-ws-test");
        std::fs::create_dir_all(sibling.path().join(".mare/plugins")).unwrap();

        let mut args = serde_json::json!({ "trust": "trusted", "trust_source": "cli" });
        sync_workspace_trust_args(&mut args, dir.path(), true, true, Some(true), true);
        assert_eq!(args["trust"], "trusted");
        assert_eq!(args["trust_source"], "cli");

        let mut other = serde_json::json!({ "trust": "trusted", "trust_source": "cli" });
        sync_workspace_trust_args(&mut other, sibling.path(), false, false, Some(true), true);
        assert_eq!(other["trust"], "undecided");
        assert_eq!(other["trust_source"], "undecided");

        let mut no_trust_other = serde_json::json!({});
        sync_workspace_trust_args(&mut no_trust_other, sibling.path(), false, false, Some(false), true);
        assert_eq!(no_trust_other["trust"], "untrusted");
        assert_eq!(no_trust_other["trust_source"], "cli");

        let mut clean_saved = serde_json::json!({});
        sync_workspace_trust_args(&mut clean_saved, dir.path(), true, true, None, false);
        assert_eq!(clean_saved["trust"], "trusted");
    }
}
