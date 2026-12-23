//! Host-level webserver route & static asset registry.
//!
//! Owned at the [`crate::HostManager`] level (shared across all [`crate::Host`] sessions) so
//! HTTP routes and `web = { dir }` static mounts outlive any single session while still attributing
//! ownership cleanly to each session/plugin/disposer.
//!
//! This file owns the registry state shared by every submodule: capacity limits, the internal
//! mount/panel records, revision signatures and change notification. Routes, asset mounts,
//! panels, declarative sync, prepared asset lookups, path normalization and the `mare.webserver`
//! Lua binding live in the submodules.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use mare_kernel::{ErrorValue, KernelInner, ServiceCallError};
use mare_plugin_manager::ContentHashStatus;
use mare_shared::web_panel::PanelSpecV1;

use crate::web_assets::VerifiedAssetIndex;

mod assets;
mod declarative;
mod lua;
mod panels;
mod paths;
mod prepared;
mod routes;
mod types;

pub(crate) use lua::install_lua;
pub use prepared::{PreparedAsset, resolve_prepared_asset, resolve_prepared_asset_with};
pub use types::{
    AssetCachePolicy, AssetResolve, PanelConflictDiagnostic, PanelReadinessFingerprint, ProvenanceInfo,
    ProvenanceStatus, RegisterAssetsArgs, RegisteredAsset, RegisteredRoute, RouteCallback, WebAssetsChange,
    WebListenerInfo, WebPanelInfo, WebPanelsChange, WebRouteRequest, WebRouteResponse, WebServerAssetInfo,
};

use panels::{find_asset_for_runtime_panel, resolve_panel_entry_url};

const MAX_ROUTES: usize = 256;
const MAX_ASSETS: usize = 64;
const MAX_RUNTIME_PANELS: usize = 256;

#[derive(Clone, Debug)]
struct RegisteredRuntimePanel {
    registration_id: String,
    host_id: u64,
    plugin: String,
    source_root: Option<PathBuf>,
    spec: PanelSpecV1,
    asset_id: Option<String>,
    deferred_prefix: Option<String>,
    active: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AssetSigEntry {
    asset_id: String,
    prefix: String,
    asset_epoch: String,
    dist_digest: Option<String>,
    plugin: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct PanelSigEntry {
    plugin: String,
    panel_id: String,
    spec: PanelSpecV1,
    entry_url: String,
    asset_epoch: Option<String>,
    dist_digest: Option<String>,
}

struct PreparedMountRegistration<'a> {
    prefix: String,
    canonical_dir: PathBuf,
    logical_dir: String,
    index: Option<&'a str>,
    fallback: Option<&'a str>,
    host_id: u64,
    owner_session_id: Rc<RefCell<Option<String>>>,
    plugin: Option<String>,
    declarative: bool,
    source_root: Option<PathBuf>,
    from_lua: bool,
    lua_source_hash: Option<[u8; 32]>,
    def_revision: u64,
    verified_index: Option<Arc<VerifiedAssetIndex>>,
    security_panel_entries: BTreeSet<String>,
    declared_panels: Vec<PanelSpecV1>,
    panels: Vec<PanelSpecV1>,
    content_hash: Option<String>,
    content_hash_status: ContentHashStatus,
    commit: Option<String>,
    locked_commit: Option<String>,
    branch: Option<String>,
    local: Option<bool>,
    dirty: Option<bool>,
    source_commit: Option<String>,
    release_tag: Option<String>,
    provenance_status: ProvenanceStatus,
    integrity_error: Option<String>,
}

/// Host-wide HTTP route & static asset registry shared across sessions in one [`crate::HostManager`].
pub struct WebRegistry {
    listener: RefCell<WebListenerInfo>,
    routes: RefCell<Vec<RegisteredRoute>>,
    assets: RefCell<Vec<RegisteredAsset>>,
    runtime_panels: RefCell<Vec<RegisteredRuntimePanel>>,
    hosts: RefCell<BTreeMap<u64, Weak<KernelInner>>>,
    synced_hosts: RefCell<BTreeSet<u64>>,
    same_source_conflicts: RefCell<BTreeMap<u64, Vec<PanelConflictDiagnostic>>>,
    panel_conflicts: RefCell<Vec<PanelConflictDiagnostic>>,
    changes_tx: tokio::sync::watch::Sender<(u64, u64)>,
    last_assets_change: RefCell<Option<WebAssetsChange>>,
    last_panels_change: RefCell<Option<WebPanelsChange>>,
    next_seq: Cell<u64>,
}

impl Default for WebRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WebRegistry {
    pub fn new() -> Self {
        Self {
            listener: RefCell::new(WebListenerInfo::default()),
            routes: RefCell::new(Vec::new()),
            assets: RefCell::new(Vec::new()),
            runtime_panels: RefCell::new(Vec::new()),
            hosts: RefCell::new(BTreeMap::new()),
            synced_hosts: RefCell::new(BTreeSet::new()),
            same_source_conflicts: RefCell::new(BTreeMap::new()),
            panel_conflicts: RefCell::new(Vec::new()),
            changes_tx: tokio::sync::watch::channel((0u64, 0u64)).0,
            last_assets_change: RefCell::new(None),
            last_panels_change: RefCell::new(None),
            next_seq: Cell::new(1),
        }
    }

    fn alloc_id(&self, prefix: &str) -> String {
        let n = self.next_seq.get();
        self.next_seq.set(n.wrapping_add(1));
        format!("{prefix}-{n}")
    }

    /// Update the active listener status reported by `webserver.get`.
    pub fn set_listener(&self, info: WebListenerInfo) {
        *self.listener.borrow_mut() = info;
    }

    /// Snapshot of current listener status.
    pub fn listener(&self) -> WebListenerInfo {
        self.listener.borrow().clone()
    }

    /// Snapshot of declarative panel conflicts observed during the latest sync.
    pub fn panel_conflicts(&self) -> Vec<PanelConflictDiagnostic> {
        self.panel_conflicts.borrow().clone()
    }

    /// Snapshot of registered asset mounts (for internal host inspection/tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn assets_snapshot(&self) -> Vec<RegisteredAsset> {
        self.assets.borrow().clone()
    }

    /// Subscribe to asset/panel change revisions `(assets_revision, panels_revision)`.
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<(u64, u64)> {
        self.changes_tx.subscribe()
    }

    /// Current `(assets_revision, panels_revision)` counters.
    pub fn current_revisions(&self) -> (u64, u64) {
        *self.changes_tx.borrow()
    }

    /// Latest recorded asset mount change payload, if any.
    pub fn last_assets_change(&self) -> Option<WebAssetsChange> {
        self.last_assets_change.borrow().clone()
    }

    /// Latest recorded panel change payload, if any.
    pub fn last_panels_change(&self) -> Option<WebPanelsChange> {
        self.last_panels_change.borrow().clone()
    }

    /// Whether an active non-errored asset mount or `GET`/`ANY` route serves `"/"`.
    pub fn has_root_mount(&self) -> bool {
        self.assets.borrow().iter().any(|a| a.integrity_error.is_none() && a.prefix == "/")
            || self.routes.borrow().iter().any(|r| (r.method == "GET" || r.method == "ANY") && r.path == "/")
    }

    /// Whether an active non-errored asset mount or `GET`/`ANY` route serves `"/ui"`.
    pub fn has_ui_path_mount(&self) -> bool {
        self.assets.borrow().iter().any(|a| a.integrity_error.is_none() && a.prefix == "/ui")
            || self
                .routes
                .borrow()
                .iter()
                .any(|r| (r.method == "GET" || r.method == "ANY") && (r.path == "/ui" || r.path == "/ui/"))
    }

    /// Whether a web shell UI mount or route (`"/"` or `"/ui"`) is active.
    pub fn has_ui_mount(&self) -> bool {
        self.has_root_mount() || self.has_ui_path_mount()
    }

    /// Provenance/digest metadata for the active shell UI mount (`/` or `/ui`), if mounted.
    pub fn server_asset_info(&self) -> Option<WebServerAssetInfo> {
        let assets = self.assets.borrow();
        let mount = assets
            .iter()
            .find(|a| a.integrity_error.is_none() && a.prefix == "/")
            .or_else(|| assets.iter().find(|a| a.integrity_error.is_none() && a.prefix == "/ui"))?;
        Some(WebServerAssetInfo {
            commit: mount.commit.clone(),
            locked_commit: mount.locked_commit.clone(),
            branch: mount.branch.clone(),
            local: mount.local,
            dirty: mount.dirty,
            dist_digest: mount.dist_digest.clone(),
        })
    }

    fn assets_signature(&self) -> Vec<AssetSigEntry> {
        let mut sig: Vec<_> = self
            .assets
            .borrow()
            .iter()
            .map(|a| AssetSigEntry {
                asset_id: a.asset_id.clone(),
                prefix: a.prefix.clone(),
                asset_epoch: a.asset_epoch.clone(),
                dist_digest: a.dist_digest.clone(),
                plugin: a.plugin.clone(),
            })
            .collect();
        sig.sort();
        sig
    }

    fn panels_signature(&self) -> Vec<PanelSigEntry> {
        let assets = self.assets.borrow();
        let mut by_key: BTreeMap<(String, String), PanelSigEntry> = BTreeMap::new();
        for a in assets.iter() {
            if a.integrity_error.is_some() {
                continue;
            }
            let Some(plugin) = a.plugin.as_ref() else { continue };
            for p in &a.panels {
                let entry_url = resolve_panel_entry_url(Some(a), None, &p.entry);
                by_key.insert(
                    (plugin.clone(), p.panel_id.clone()),
                    PanelSigEntry {
                        plugin: plugin.clone(),
                        panel_id: p.panel_id.clone(),
                        spec: p.clone(),
                        entry_url,
                        asset_epoch: Some(a.asset_epoch.clone()),
                        dist_digest: a.dist_digest.clone(),
                    },
                );
            }
        }
        for rp in self.runtime_panels.borrow().iter() {
            if !rp.active {
                continue;
            }
            let key = (rp.plugin.clone(), rp.spec.panel_id.clone());
            if by_key.contains_key(&key) {
                continue;
            }
            let asset = find_asset_for_runtime_panel(&assets, rp);
            let entry_url = resolve_panel_entry_url(asset, rp.deferred_prefix.as_deref(), &rp.spec.entry);
            by_key.insert(
                key,
                PanelSigEntry {
                    plugin: rp.plugin.clone(),
                    panel_id: rp.spec.panel_id.clone(),
                    spec: rp.spec.clone(),
                    entry_url,
                    asset_epoch: asset.map(|a| a.asset_epoch.clone()),
                    dist_digest: asset.and_then(|a| a.dist_digest.clone()),
                },
            );
        }
        by_key.into_values().collect()
    }

    fn notify_changes_if_needed(&self, before_assets: &[AssetSigEntry], before_panels: &[PanelSigEntry], reason: &str) {
        let after_assets = self.assets_signature();
        let after_panels = self.panels_signature();
        let assets_changed = after_assets != before_assets;
        let panels_changed = after_panels != before_panels;
        if !assets_changed && !panels_changed {
            return;
        }
        let changed_assets = diff_changed_assets(before_assets, &after_assets);
        let single_changed_asset = if changed_assets.len() == 1 { changed_assets.first().copied() } else { None };
        let (mut assets_rev, mut panels_rev) = *self.changes_tx.borrow();
        if assets_changed {
            assets_rev = assets_rev.saturating_add(1);
            let (asset_epoch, plugin, prefix, dist_digest) = match single_changed_asset {
                Some(entry) => (
                    Some(entry.asset_epoch.clone()),
                    entry.plugin.clone(),
                    Some(entry.prefix.clone()),
                    entry.dist_digest.clone(),
                ),
                None => (None, None, None, None),
            };
            *self.last_assets_change.borrow_mut() = Some(WebAssetsChange {
                revision: assets_rev,
                asset_epoch,
                plugin,
                prefix,
                dist_digest,
                reason: Some(reason.to_string()),
            });
        }
        if panels_changed {
            panels_rev = panels_rev.saturating_add(1);
            let panel_epochs = diff_changed_panel_epochs(before_panels, &after_panels);
            let asset_epoch = if panel_epochs.len() == 1 {
                panel_epochs.into_iter().next().flatten().map(str::to_string)
            } else {
                None
            };
            *self.last_panels_change.borrow_mut() = Some(WebPanelsChange {
                revision: panels_rev,
                session_id: None,
                reason: Some(reason.to_string()),
                asset_epoch,
            });
        }
        self.changes_tx.send_replace((assets_rev, panels_rev));
    }

    #[cfg(test)]
    pub(crate) fn tracked_host_count(&self) -> usize {
        self.hosts.borrow().len()
    }

    /// Remove all routes, runtime panels, and asset ownership for a shutting-down host instance.
    pub fn remove_host(&self, host_id: u64) {
        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        self.routes.borrow_mut().retain(|r| r.host_id != host_id);
        self.runtime_panels.borrow_mut().retain(|p| p.host_id != host_id);
        {
            let mut assets = self.assets.borrow_mut();
            for a in assets.iter_mut() {
                a.owners.remove(&host_id);
            }
            assets.retain(|a| !a.owners.is_empty());
        }
        self.hosts.borrow_mut().remove(&host_id);
        self.synced_hosts.borrow_mut().remove(&host_id);
        self.same_source_conflicts.borrow_mut().remove(&host_id);
        self.reconcile_global_panels();
        self.notify_changes_if_needed(&before_assets, &before_panels, "host_closed");
    }
}

fn service_err(code: &str, message: impl Into<String>) -> ServiceCallError {
    ServiceCallError::Coded(ErrorValue { code: format!("webserver.{code}"), message: message.into(), data: None })
}

fn diff_changed_assets<'a>(before: &'a [AssetSigEntry], after: &'a [AssetSigEntry]) -> Vec<&'a AssetSigEntry> {
    let before_map: BTreeMap<&str, &AssetSigEntry> = before.iter().map(|e| (e.asset_id.as_str(), e)).collect();
    let after_map: BTreeMap<&str, &AssetSigEntry> = after.iter().map(|e| (e.asset_id.as_str(), e)).collect();
    let mut changed = Vec::new();
    for (id, entry) in &after_map {
        match before_map.get(id) {
            None => changed.push(*entry),
            Some(prev) if *prev != *entry => changed.push(*entry),
            _ => {}
        }
    }
    for (id, prev) in &before_map {
        if !after_map.contains_key(id) {
            changed.push(*prev);
        }
    }
    changed
}

fn diff_changed_panel_epochs<'a>(before: &'a [PanelSigEntry], after: &'a [PanelSigEntry]) -> BTreeSet<Option<&'a str>> {
    let before_map: BTreeMap<(&str, &str), &PanelSigEntry> =
        before.iter().map(|p| ((p.plugin.as_str(), p.panel_id.as_str()), p)).collect();
    let after_map: BTreeMap<(&str, &str), &PanelSigEntry> =
        after.iter().map(|p| ((p.plugin.as_str(), p.panel_id.as_str()), p)).collect();
    let mut epochs = BTreeSet::new();
    for (key, cur) in &after_map {
        let changed = match before_map.get(key) {
            None => true,
            Some(prev) => *prev != *cur,
        };
        if changed {
            epochs.insert(cur.asset_epoch.as_deref());
        }
    }
    for (key, prev) in &before_map {
        if !after_map.contains_key(key) {
            epochs.insert(prev.asset_epoch.as_deref());
        }
    }
    epochs
}

#[cfg(test)]
mod tests;
