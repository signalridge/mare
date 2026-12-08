//! Host-level webserver route & static asset registry.
//!
//! Owned at the [`crate::HostManager`] level (shared across all [`crate::Host`] sessions) so
//! HTTP routes and `web = { dir }` static mounts outlive any single session while still attributing
//! ownership cleanly to each session/plugin/disposer.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use mlua::{Function, Lua, Table, Value};
use sha2::{Digest, Sha256};

use mare_kernel::{ErrorValue, Kernel, KernelInner, Origin, ServiceCallError};
use mare_plugin_manager::{ContentHashStatus, PackageProvenance, TagVerification};
use mare_shared::web_panel::{
    MARE_ASSETS_V1_PREFIX, MARE_RESERVED_NAMESPACE, MAX_PANELS_PER_PLUGIN, PanelSpecV1, is_valid_sha256_hex,
    validate_normalized_relative_path,
};

use crate::web_assets::{
    MAX_STATIC_FILE_BYTES, VerifiedAssetIndex, content_type_for, index_dist_dir_unmanifested, stream_file_sha256,
    strong_etag_from_raw, verify_build_manifest_and_index,
};

const MAX_ROUTES: usize = 256;

/// Caller-scoped panel readiness snapshot tuple `(plugin, panel_id, ready, unavailable_reason, methods)`.
pub type PanelReadinessFingerprint = (String, String, bool, Option<String>, Vec<String>);
const MAX_ASSETS: usize = 64;
const MAX_RUNTIME_PANELS: usize = 256;
const RESERVED_PATHS: &[&str] = &["/readyz", "/healthz", "/rpc"];
const ALLOWED_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "ANY"];

/// HTTP cache policy for a resolved static asset representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetCachePolicy {
    NoStore,
    PrivateNoCache,
    PrivateImmutable,
}

impl AssetCachePolicy {
    pub fn as_header_value(self) -> &'static str {
        match self {
            Self::NoStore => "no-store",
            Self::PrivateNoCache => "private, no-cache",
            Self::PrivateImmutable => "private, max-age=31536000, immutable",
        }
    }
}

/// Verified build/checkout provenance status of a registered static asset mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceStatus {
    ReleaseVerified,
    CommitPin,
    LocalDev,
    Unverified,
    Mismatch,
}

impl ProvenanceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReleaseVerified => "release_verified",
            Self::CommitPin => "commit_pin",
            Self::LocalDev => "local_dev",
            Self::Unverified => "unverified",
            Self::Mismatch => "mismatch",
        }
    }
}

/// Structured panel declaration conflict diagnostic (`webserver.panel_conflict`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PanelConflictDiagnostic {
    pub code: String,
    pub plugin: String,
    pub panel_id: String,
    pub message: String,
}

/// Verified provenance metadata surfaced on panels and asset mounts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProvenanceInfo {
    pub status: ProvenanceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_tag: Option<String>,
}

/// Evaluated panel descriptor returned by `webserver.list_panels`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WebPanelInfo {
    pub panel_id: String,
    pub plugin: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub slot: String,
    pub entry: String,
    pub entry_url: String,
    pub scope: String,
    #[serde(default)]
    pub requires_services: Vec<mare_shared::web_panel::PanelServiceRequirement>,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default)]
    pub requires_remote_admin: bool,
    pub order: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dist_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceInfo>,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl WebPanelInfo {
    /// Whether this panel's lifecycle is scoped to individual sessions (`scope == "session"`).
    pub fn is_session_scoped(&self) -> bool {
        self.scope == mare_shared::web_panel::PanelScope::Session.as_str()
    }
}

/// Shell asset provenance metadata surfaced on `initialize.server`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebServerAssetInfo {
    pub commit: Option<String>,
    pub locked_commit: Option<String>,
    pub branch: Option<String>,
    pub local: Option<bool>,
    pub dirty: Option<bool>,
    pub dist_digest: Option<String>,
}

/// Change event emitted when mounted static assets change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAssetsChange {
    pub revision: u64,
    pub asset_epoch: Option<String>,
    pub plugin: Option<String>,
    pub prefix: Option<String>,
    pub dist_digest: Option<String>,
    pub reason: Option<String>,
}

/// Change event emitted when published panels or panel specs change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPanelsChange {
    pub revision: u64,
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub asset_epoch: Option<String>,
}

/// Public listener status snapshot returned by `webserver.get`.
#[derive(Clone, Debug, Default)]
pub struct WebListenerInfo {
    pub running: bool,
    pub url: Option<String>,
    pub ws_url: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: bool,
    pub is_loopback: bool,
    pub trusted_hosts: Vec<String>,
}

/// Incoming HTTP request metadata forwarded to a registered route handler.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WebRouteRequest {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

fn deserialize_string_headers<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<BTreeMap<String, serde_json::Value>> = serde::Deserialize::deserialize(deserializer)?;
    Ok(raw.unwrap_or_default().into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string()))).collect())
}

fn deserialize_body_or_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<serde_json::Value> = serde::Deserialize::deserialize(deserializer)?;
    Ok(raw.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string())
}

/// HTTP response returned by a registered route handler.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct WebRouteResponse {
    pub status: u16,
    #[serde(default, deserialize_with = "deserialize_string_headers")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_body_or_default")]
    pub body: String,
}

type BoxRouteFuture = Pin<Box<dyn Future<Output = Result<WebRouteResponse, String>>>>;
pub type RouteCallback = Rc<dyn Fn(WebRouteRequest) -> BoxRouteFuture>;

#[derive(Clone)]
pub struct RegisteredRoute {
    pub route_id: String,
    pub method: String,
    pub path: String,
    pub host_id: u64,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub handler: RouteCallback,
}

#[derive(Clone, Debug)]
pub struct RegisteredAsset {
    pub asset_id: String,
    pub asset_epoch: String,
    pub prefix: String,
    pub canonical_dir: PathBuf,
    pub logical_dir: String,
    pub index: String,
    pub fallback: Option<String>,
    pub owners: BTreeSet<u64>,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub declarative: bool,
    pub dist_digest: Option<String>,
    pub verified_index: Option<Arc<VerifiedAssetIndex>>,
    pub(crate) source_root: Option<PathBuf>,
    pub(crate) authoritative_from_lua: bool,
    pub(crate) authoritative_lua_hash: Option<[u8; 32]>,
    pub(crate) authoritative_def_revision: u64,
    pub(crate) security_panel_entries: BTreeSet<String>,
    pub(crate) declared_panels: Vec<PanelSpecV1>,
    pub panels: Vec<PanelSpecV1>,
    pub content_hash: Option<String>,
    pub content_hash_status: ContentHashStatus,
    pub commit: Option<String>,
    pub locked_commit: Option<String>,
    pub branch: Option<String>,
    pub local: Option<bool>,
    pub dirty: Option<bool>,
    pub source_commit: Option<String>,
    pub release_tag: Option<String>,
    pub provenance_status: ProvenanceStatus,
    pub integrity_error: Option<String>,
}

/// Outcome of resolving a static asset request against registered mounts.
#[derive(Debug)]
pub enum AssetResolve {
    NotMatched,
    MethodNotAllowed,
    BadRequest(&'static str),
    NotFound,
    TooLarge,
    File {
        content_type: &'static str,
        content_length: u64,
        etag: String,
        dist_digest: Option<String>,
        cache_control: &'static str,
        is_panel_entry: bool,
        bytes: bytes::Bytes,
        content_encoding: Option<&'static str>,
        head_only: bool,
    },
}

/// Parameters for [`WebRegistry::register_assets`].
pub struct RegisterAssetsArgs<'a> {
    pub prefix: &'a str,
    pub dir: &'a Path,
    pub root_guard: Option<&'a Path>,
    pub index: Option<&'a str>,
    pub fallback: Option<&'a str>,
    pub host_id: u64,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub declarative: bool,
}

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

impl RegisteredAsset {
    fn provenance_info(&self) -> ProvenanceInfo {
        ProvenanceInfo {
            status: self.provenance_status,
            commit: self.commit.clone(),
            locked_commit: self.locked_commit.clone(),
            branch: self.branch.clone(),
            local: self.local,
            dirty: self.dirty,
            source_commit: self.source_commit.clone(),
            release_tag: self.release_tag.clone(),
        }
    }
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

    /// Whether any declarative or runtime panel is currently registered.
    pub fn has_any_panels(&self) -> bool {
        self.assets.borrow().iter().any(|a| a.integrity_error.is_none() && !a.panels.is_empty())
            || self.runtime_panels.borrow().iter().any(|p| p.active)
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

    pub fn list_routes(&self) -> Vec<serde_json::Value> {
        self.routes
            .borrow()
            .iter()
            .map(|r| {
                let mut obj = serde_json::json!({
                    "route_id": r.route_id,
                    "method": r.method,
                    "path": r.path,
                });
                if let Some(sid) = r.owner_session_id.borrow().as_ref() {
                    obj["owner_session_id"] = sid.clone().into();
                }
                if let Some(p) = &r.plugin {
                    obj["plugin"] = p.clone().into();
                }
                obj
            })
            .collect()
    }

    pub fn list_assets(&self) -> Vec<serde_json::Value> {
        self.assets
            .borrow()
            .iter()
            .map(|a| {
                let mut obj = serde_json::json!({
                    "asset_id": a.asset_id,
                    "asset_epoch": a.asset_epoch,
                    "prefix": a.prefix,
                    "dir": a.logical_dir,
                    "index": a.index,
                    "content_hash_status": a.content_hash_status.as_str(),
                    "provenance_status": a.provenance_status.as_str(),
                });
                if let Some(fb) = &a.fallback {
                    obj["fallback"] = fb.clone().into();
                }
                if let Some(p) = &a.plugin {
                    obj["plugin"] = p.clone().into();
                }
                if let Some(dd) = &a.dist_digest {
                    obj["dist_digest"] = dd.clone().into();
                }
                if let Some(ch) = &a.content_hash {
                    obj["content_hash"] = ch.clone().into();
                }
                if let Some(c) = &a.commit {
                    obj["commit"] = c.clone().into();
                }
                if let Some(lc) = &a.locked_commit {
                    obj["locked_commit"] = lc.clone().into();
                }
                if let Some(b) = &a.branch {
                    obj["branch"] = b.clone().into();
                }
                if let Some(local) = a.local {
                    obj["local"] = local.into();
                }
                if let Some(dirty) = a.dirty {
                    obj["dirty"] = dirty.into();
                }
                if let Some(sc) = &a.source_commit {
                    obj["source_commit"] = sc.clone().into();
                }
                if let Some(rt) = &a.release_tag {
                    obj["release_tag"] = rt.clone().into();
                }
                obj
            })
            .collect()
    }

    pub fn register_route(
        &self,
        method: &str,
        path: &str,
        host_id: u64,
        owner_session_id: Rc<RefCell<Option<String>>>,
        plugin: Option<String>,
        handler: RouteCallback,
    ) -> Result<String, ServiceCallError> {
        let method = normalize_route_method(method)?;
        let path = normalize_route_path(path)?;
        let mut routes = self.routes.borrow_mut();
        if routes.len() >= MAX_ROUTES {
            return Err(service_err("route_limit_reached", "maximum number of registered HTTP routes reached"));
        }
        if routes.iter().any(|r| r.path == path && (r.method == method || r.method == "ANY" || method == "ANY")) {
            return Err(service_err("route_conflict", format!("route already registered for {method} {path}")));
        }
        let route_id = self.alloc_id("route");
        routes.push(RegisteredRoute {
            route_id: route_id.clone(),
            method,
            path,
            host_id,
            owner_session_id,
            plugin,
            handler,
        });
        Ok(route_id)
    }

    pub fn unregister_route(&self, route_id: &str) -> bool {
        let mut routes = self.routes.borrow_mut();
        let before = routes.len();
        routes.retain(|r| r.route_id != route_id);
        routes.len() != before
    }

    /// Register a static asset directory mount under `args.prefix`.
    pub fn register_assets(&self, args: RegisterAssetsArgs<'_>) -> Result<String, ServiceCallError> {
        self.register_assets_with_logical_root(args, None)
    }

    fn register_assets_with_logical_root(
        &self,
        args: RegisterAssetsArgs<'_>,
        logical_root: Option<&Path>,
    ) -> Result<String, ServiceCallError> {
        let prefix = normalize_asset_prefix(args.prefix)?;
        let canonical_dir = canonicalize_asset_dir(args.dir, args.root_guard)?;
        let logical_dir = safe_asset_display_dir(&canonical_dir, logical_root.or(args.root_guard), args.dir);
        let (commit, dirty) = mare_plugin_manager::dir_git_provenance(&canonical_dir);
        let input = PreparedMountRegistration {
            prefix,
            canonical_dir,
            logical_dir,
            index: args.index,
            fallback: args.fallback,
            host_id: args.host_id,
            owner_session_id: args.owner_session_id,
            plugin: args.plugin,
            declarative: args.declarative,
            source_root: None,
            from_lua: false,
            lua_source_hash: None,
            def_revision: 0,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: None,
        };
        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        let asset_id = self.insert_registered_asset(input)?;
        self.reconcile_global_panels();
        self.notify_changes_if_needed(&before_assets, &before_panels, "assets_registered");
        Ok(asset_id)
    }

    fn insert_registered_asset(&self, input: PreparedMountRegistration<'_>) -> Result<String, ServiceCallError> {
        let index = normalize_rel_file(input.index.unwrap_or("index.html"))
            .ok_or_else(|| service_err("invalid_asset_dir", "invalid index file name"))?;
        let fallback = match input.fallback {
            Some(fb) => Some(
                normalize_rel_file(fb).ok_or_else(|| service_err("invalid_asset_dir", "invalid fallback file name"))?,
            ),
            None => None,
        };
        let dist_digest = input.verified_index.as_ref().map(|idx| idx.dist_digest.clone());
        let mut assets = self.assets.borrow_mut();
        if input.declarative
            && let Some(existing) = assets.iter_mut().find(|a| {
                a.declarative
                    && a.prefix == input.prefix
                    && a.plugin == input.plugin
                    && a.source_root == input.source_root
                    && !a.owners.contains(&input.host_id)
            })
        {
            let same_lua_source = existing.authoritative_from_lua == input.from_lua
                && existing.authoritative_lua_hash == input.lua_source_hash;

            if declarative_mount_matches_exactly(existing, &input, &index, &fallback, &dist_digest) {
                if same_lua_source {
                    existing.authoritative_def_revision = existing.authoritative_def_revision.max(input.def_revision);
                } else if input.def_revision >= existing.authoritative_def_revision {
                    existing.authoritative_from_lua = input.from_lua;
                    existing.authoritative_lua_hash = input.lua_source_hash;
                    existing.authoritative_def_revision = input.def_revision;
                }
                existing.owners.insert(input.host_id);
                return Ok(existing.asset_id.clone());
            }
            // Consistency rule across co-owners: block downgrade only when the incoming Lua
            // declaration origin/content differs AND comes from a strictly older definition revision.
            // Identical Lua source content always allows fresh disk/manifest/provenance updates.
            if !same_lua_source && input.def_revision < existing.authoritative_def_revision {
                existing.owners.insert(input.host_id);
                return Ok(existing.asset_id.clone());
            }
            // Upgrade the shared declarative mount atomically to the new generation, preserving
            // active co-owners and rotating `asset_epoch`.
            existing.asset_epoch = self.alloc_id("epoch");
            existing.canonical_dir = input.canonical_dir;
            existing.logical_dir = input.logical_dir;
            existing.index = index;
            existing.fallback = fallback;
            existing.owners.insert(input.host_id);
            existing.owner_session_id = input.owner_session_id;
            existing.authoritative_from_lua = input.from_lua;
            existing.authoritative_lua_hash = input.lua_source_hash;
            existing.authoritative_def_revision = if same_lua_source {
                existing.authoritative_def_revision.max(input.def_revision)
            } else {
                input.def_revision
            };
            existing.dist_digest = dist_digest;
            existing.verified_index = input.verified_index;
            existing.security_panel_entries = input.security_panel_entries;
            existing.declared_panels = input.declared_panels;
            existing.panels = input.panels;
            existing.content_hash = input.content_hash;
            existing.content_hash_status = input.content_hash_status;
            existing.commit = input.commit;
            existing.locked_commit = input.locked_commit;
            existing.branch = input.branch;
            existing.local = input.local;
            existing.dirty = input.dirty;
            existing.source_commit = input.source_commit;
            existing.release_tag = input.release_tag;
            existing.provenance_status = input.provenance_status;
            existing.integrity_error = input.integrity_error;
            return Ok(existing.asset_id.clone());
        }
        if assets.len() >= MAX_ASSETS {
            return Err(service_err("invalid_asset_dir", "maximum number of asset mounts reached"));
        }
        if assets.iter().any(|a| a.prefix == input.prefix) {
            return Err(service_err(
                "asset_conflict",
                format!("asset mount already exists for prefix `{}`", input.prefix),
            ));
        }
        let asset_id = self.alloc_id("asset");
        let asset_epoch = self.alloc_id("epoch");
        assets.push(RegisteredAsset {
            asset_id: asset_id.clone(),
            asset_epoch,
            prefix: input.prefix,
            canonical_dir: input.canonical_dir,
            logical_dir: input.logical_dir,
            index,
            fallback,
            owners: BTreeSet::from([input.host_id]),
            owner_session_id: input.owner_session_id,
            plugin: input.plugin,
            declarative: input.declarative,
            source_root: input.source_root,
            authoritative_from_lua: input.from_lua,
            authoritative_lua_hash: input.lua_source_hash,
            authoritative_def_revision: input.def_revision,
            dist_digest,
            verified_index: input.verified_index,
            security_panel_entries: input.security_panel_entries,
            declared_panels: input.declared_panels,
            panels: input.panels,
            content_hash: input.content_hash,
            content_hash_status: input.content_hash_status,
            commit: input.commit,
            locked_commit: input.locked_commit,
            branch: input.branch,
            local: input.local,
            dirty: input.dirty,
            source_commit: input.source_commit,
            release_tag: input.release_tag,
            provenance_status: input.provenance_status,
            integrity_error: input.integrity_error,
        });
        Ok(asset_id)
    }

    pub fn unregister_asset(&self, asset_id: &str) -> bool {
        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        let removed = {
            let mut assets = self.assets.borrow_mut();
            let before = assets.len();
            assets.retain(|a| a.asset_id != asset_id);
            assets.len() != before
        };
        if removed {
            for rp in self.runtime_panels.borrow_mut().iter_mut() {
                if rp.asset_id.as_deref() == Some(asset_id) {
                    rp.asset_id = None;
                }
            }
            self.reconcile_global_panels();
            self.notify_changes_if_needed(&before_assets, &before_panels, "assets_unregistered");
        }
        removed
    }

    /// Register a runtime web panel for `plugin`, returning its disposable `registration_id`.
    pub fn register_panel(
        &self,
        host_id: u64,
        kernel: Option<&Kernel>,
        plugin: impl Into<String>,
        spec: PanelSpecV1,
    ) -> Result<String, ServiceCallError> {
        let plugin = plugin.into();
        if let Some(k) = kernel {
            self.hosts.borrow_mut().insert(host_id, k.weak());
        }
        let spec = mare_shared::web_panel::validate_panel_list(vec![spec])
            .map_err(|e| service_err("invalid_panel", e))?
            .into_iter()
            .next()
            .expect("single validated panel");

        let source_root = self.resolve_runtime_panel_source_root(host_id, kernel, &plugin);

        {
            let panels = self.runtime_panels.borrow();
            if panels.len() >= MAX_RUNTIME_PANELS {
                return Err(service_err(
                    "panel_limit_reached",
                    format!("maximum of {MAX_RUNTIME_PANELS} runtime panels reached"),
                ));
            }
            let mut distinct_owned: BTreeSet<String> = self
                .assets
                .borrow()
                .iter()
                .filter(|a| a.plugin.as_deref() == Some(&plugin))
                .flat_map(|a| a.declared_panels.iter().map(|p| p.panel_id.clone()))
                .collect();
            for p in panels.iter().filter(|p| p.plugin == plugin) {
                distinct_owned.insert(p.spec.panel_id.clone());
            }
            if !distinct_owned.contains(&spec.panel_id) && distinct_owned.len() >= MAX_PANELS_PER_PLUGIN {
                return Err(service_err(
                    "panel_limit_reached",
                    format!("plugin `{plugin}` exceeds maximum of {MAX_PANELS_PER_PLUGIN} panels"),
                ));
            }

            let is_poisoned_key = self
                .same_source_conflicts
                .borrow()
                .values()
                .flatten()
                .chain(self.panel_conflicts.borrow().iter())
                .any(|c| c.plugin == plugin && (c.panel_id == spec.panel_id || c.panel_id == "*"));
            if is_poisoned_key {
                let msg = format!("panel `{plugin}/{}` conflicts with existing declarations", spec.panel_id);
                if let Some(k) = kernel {
                    k.add_problem(format!("webserver.panel_conflict: {msg}"));
                }
                return Err(service_err("panel_conflict", msg));
            }

            if self.assets.borrow().iter().any(|a| {
                a.plugin.as_deref() == Some(&plugin) && a.declared_panels.iter().any(|d| d.panel_id == spec.panel_id)
            }) {
                let msg = format!("panel `{plugin}/{}` is already declared declaratively", spec.panel_id);
                if let Some(k) = kernel {
                    k.add_problem(format!("webserver.panel_conflict: {msg}"));
                }
                return Err(service_err("panel_conflict", msg));
            }

            for existing in panels.iter().filter(|p| p.plugin == plugin && p.spec.panel_id == spec.panel_id) {
                if existing.host_id == host_id {
                    let msg = format!("panel `{plugin}/{}` is already registered in this host", spec.panel_id);
                    if let Some(k) = kernel {
                        k.add_problem(format!("webserver.panel_conflict: {msg}"));
                    }
                    return Err(service_err("panel_conflict", msg));
                }
                let same_declarative_source = existing.source_root.is_some() && existing.source_root == source_root;
                if existing.spec != spec || !same_declarative_source {
                    let msg = format!(
                        "panel `{plugin}/{}` conflicts with an existing registration from a different source or specification",
                        spec.panel_id
                    );
                    if let Some(k) = kernel {
                        k.add_problem(format!("webserver.panel_conflict: {msg}"));
                    }
                    if let Some(other_kernel) = self.hosts.borrow().get(&existing.host_id).and_then(Kernel::from_weak) {
                        other_kernel.add_problem(format!("webserver.panel_conflict: {msg}"));
                    }
                    return Err(service_err("panel_conflict", msg));
                }
            }
        }

        let (asset_id, deferred_prefix) = {
            let assets = self.assets.borrow();
            let matching_assets: Vec<&RegisteredAsset> = assets
                .iter()
                .filter(|a| {
                    a.plugin.as_deref() == Some(&plugin)
                        && asset_matches_runtime_source(a, host_id, source_root.as_deref())
                })
                .collect();
            if let Some(active) =
                matching_assets.iter().copied().find(|a| a.integrity_error.is_none() && asset_has_entry(a, &spec.entry))
            {
                (Some(active.asset_id.clone()), None)
            } else if matching_assets.iter().any(|a| a.integrity_error.is_some()) {
                return Err(service_err(
                    "invalid_asset_dir",
                    format!("plugin `{plugin}` asset mount failed integrity check"),
                ));
            } else if !matching_assets.is_empty() {
                return Err(service_err(
                    "invalid_asset_dir",
                    format!("panel entry `{}` not found in plugin `{plugin}` assets", spec.entry),
                ));
            } else {
                drop(assets);
                let deferred =
                    kernel.and_then(|k| find_deferred_declarative_web(k, &plugin, &spec.panel_id, &spec.entry));
                match deferred {
                    Some(Ok(prefix)) => (None, Some(prefix)),
                    Some(Err(err)) => return Err(err),
                    None => {
                        return Err(service_err(
                            "invalid_asset_dir",
                            format!("plugin `{plugin}` must mount web assets before registering panels"),
                        ));
                    }
                }
            }
        };

        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        let registration_id = self.alloc_id("panel");
        self.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: registration_id.clone(),
            host_id,
            plugin,
            source_root,
            spec,
            asset_id,
            deferred_prefix,
            active: true,
        });
        self.reconcile_global_panels();
        self.notify_changes_if_needed(&before_assets, &before_panels, "panel_registered");
        Ok(registration_id)
    }

    /// Unregister a previously registered runtime panel by `registration_id`.
    pub fn unregister_panel(&self, registration_id: &str) -> bool {
        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        let removed = {
            let mut panels = self.runtime_panels.borrow_mut();
            let before = panels.len();
            panels.retain(|p| p.registration_id != registration_id);
            panels.len() != before
        };
        if removed {
            self.reconcile_global_panels();
            self.notify_changes_if_needed(&before_assets, &before_panels, "panel_removed");
        }
        removed
    }

    /// Evaluate and list all declarative + runtime web panels deterministically sorted by
    /// `(order, plugin, panel_id)`, gating `requires_services` against `kernel` and
    /// `requires_remote_admin` against `remote_admin`.
    pub fn list_panels(&self, kernel: Option<&Kernel>, remote_admin: bool) -> Vec<WebPanelInfo> {
        self.list_panels_for_caller(kernel, remote_admin, None)
    }

    /// Evaluate and list all panels for a specific caller `ctx_id` (checking peer/owner `CallerAccess`
    /// policies on `kernel` when `caller` is `Some(ctx_id)`).
    pub fn list_panels_for_caller(
        &self,
        kernel: Option<&Kernel>,
        remote_admin: bool,
        caller: Option<u64>,
    ) -> Vec<WebPanelInfo> {
        let assets = self.assets.borrow();
        let mut by_key: BTreeMap<(String, String), WebPanelInfo> = BTreeMap::new();

        for asset in assets.iter() {
            if asset.integrity_error.is_some() {
                continue;
            }
            let Some(plugin) = asset.plugin.as_ref() else { continue };
            let provenance = Some(asset.provenance_info());
            for panel in &asset.panels {
                let entry_url = resolve_panel_entry_url(Some(asset), None, &panel.entry);
                let (ready, unavailable_reason, methods) = eval_panel_for_caller(panel, kernel, remote_admin, caller);
                by_key.insert(
                    (plugin.clone(), panel.panel_id.clone()),
                    WebPanelInfo {
                        panel_id: panel.panel_id.clone(),
                        plugin: plugin.clone(),
                        title: panel.title.clone(),
                        icon: panel.icon.clone(),
                        slot: panel.slot.clone(),
                        entry: panel.entry.clone(),
                        entry_url,
                        scope: panel.scope.as_str().to_string(),
                        requires_services: panel.requires_services.clone(),
                        methods,
                        requires_remote_admin: panel.requires_remote_admin,
                        order: panel.order,
                        asset_epoch: Some(asset.asset_epoch.clone()),
                        dist_digest: asset.dist_digest.clone(),
                        provenance: provenance.clone(),
                        ready,
                        unavailable_reason,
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
            let (ready, unavailable_reason, methods) = eval_panel_for_caller(&rp.spec, kernel, remote_admin, caller);
            by_key.insert(
                key,
                WebPanelInfo {
                    panel_id: rp.spec.panel_id.clone(),
                    plugin: rp.plugin.clone(),
                    title: rp.spec.title.clone(),
                    icon: rp.spec.icon.clone(),
                    slot: rp.spec.slot.clone(),
                    entry: rp.spec.entry.clone(),
                    entry_url,
                    scope: rp.spec.scope.as_str().to_string(),
                    requires_services: rp.spec.requires_services.clone(),
                    methods,
                    requires_remote_admin: rp.spec.requires_remote_admin,
                    order: rp.spec.order,
                    asset_epoch: asset.map(|a| a.asset_epoch.clone()),
                    dist_digest: asset.and_then(|a| a.dist_digest.clone()),
                    provenance: asset.map(RegisteredAsset::provenance_info),
                    ready,
                    unavailable_reason,
                },
            );
        }

        let mut out: Vec<WebPanelInfo> = by_key.into_values().collect();
        out.sort_by(|a, b| (a.order, &a.plugin, &a.panel_id).cmp(&(b.order, &b.plugin, &b.panel_id)));
        out
    }

    /// Deterministic readiness snapshot `(plugin, panel_id, ready, unavailable_reason)` used to
    /// detect availability changes driven by Cordis service changes or session switches.
    pub fn panel_readiness_fingerprint(
        &self,
        kernel: Option<&Kernel>,
        remote_admin: bool,
    ) -> Vec<(String, String, bool, Option<String>)> {
        self.list_panels(kernel, remote_admin)
            .into_iter()
            .map(|p| (p.plugin, p.panel_id, p.ready, p.unavailable_reason))
            .collect()
    }

    /// Service/method pair gating RPC panel-list queries and `webserver/panels-changed` delivery.
    pub fn panel_list_contract(&self) -> (&'static str, &'static str) {
        ("webserver", "list_panels")
    }

    /// Caller-scoped readiness snapshot `(plugin, panel_id, ready, unavailable_reason, methods)` used
    /// by RPC change tracking so capability grants/revocations trigger `webserver/panels-changed`.
    pub fn panel_readiness_fingerprint_for_caller(
        &self,
        kernel: Option<&Kernel>,
        remote_admin: bool,
        caller: Option<u64>,
    ) -> Vec<PanelReadinessFingerprint> {
        self.list_panels_for_caller(kernel, remote_admin, caller)
            .into_iter()
            .map(|p| (p.plugin, p.panel_id, p.ready, p.unavailable_reason, p.methods))
            .collect()
    }

    fn resolve_runtime_panel_source_root(
        &self,
        host_id: u64,
        kernel: Option<&Kernel>,
        plugin: &str,
    ) -> Option<PathBuf> {
        if let Some(sr) = self.assets.borrow().iter().find_map(|a| {
            if a.owners.contains(&host_id) && a.plugin.as_deref() == Some(plugin) {
                a.source_root.clone()
            } else {
                None
            }
        }) {
            return Some(sr);
        }
        let k = kernel?;
        let def = k.plugin_defs().into_iter().find(|d| d.name == plugin)?;
        let src_path = def.source.path.as_deref()?;
        let base_dir = if src_path.is_dir() { src_path } else { src_path.parent()? };
        dunce::canonicalize(base_dir).ok()
    }

    fn runtime_panel_entries_for_asset(&self, asset: &RegisteredAsset) -> BTreeSet<String> {
        self.runtime_panels
            .borrow()
            .iter()
            .filter(|rp| {
                rp.asset_id.as_deref() == Some(asset.asset_id.as_str())
                    || (asset.plugin.as_deref() == Some(rp.plugin.as_str())
                        && asset_matches_runtime_source(asset, rp.host_id, rp.source_root.as_deref()))
            })
            .filter_map(|rp| normalize_rel_file(&rp.spec.entry))
            .collect()
    }

    /// Recompute HostManager-wide panel uniqueness across all active mounts and runtime panels,
    /// synchronizing published `panels`, `runtime_panels`, `panel_conflicts`, and active kernels'
    /// conflict problem lines.
    fn reconcile_global_panels(&self) -> Vec<PanelConflictDiagnostic> {
        struct RuntimeKeyEntry {
            host_id: u64,
            source_root: Option<PathBuf>,
            spec: PanelSpecV1,
        }

        let mut decl_counts_by_key: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut runtime_by_key: BTreeMap<(String, String), Vec<RuntimeKeyEntry>> = BTreeMap::new();
        let mut host_declared_keys: BTreeMap<u64, BTreeSet<(String, String)>> = BTreeMap::new();
        let mut cross_mount_conflicts: Vec<PanelConflictDiagnostic> = Vec::new();
        let mut all_conflicts: Vec<PanelConflictDiagnostic> = Vec::new();
        let mut seen_same_source: BTreeSet<(String, String, String)> = BTreeSet::new();

        {
            let mut assets = self.assets.borrow_mut();
            let mut runtime_panels = self.runtime_panels.borrow_mut();

            for asset in assets.iter() {
                if asset.integrity_error.is_some() {
                    continue;
                }
                let Some(plugin) = asset.plugin.as_deref() else { continue };
                for panel in &asset.declared_panels {
                    let key = (plugin.to_string(), panel.panel_id.clone());
                    *decl_counts_by_key.entry(key.clone()).or_default() += 1;
                    for &owner in &asset.owners {
                        host_declared_keys.entry(owner).or_default().insert(key.clone());
                    }
                }
            }

            for rp in runtime_panels.iter() {
                let key = (rp.plugin.clone(), rp.spec.panel_id.clone());
                runtime_by_key.entry(key.clone()).or_default().push(RuntimeKeyEntry {
                    host_id: rp.host_id,
                    source_root: rp.source_root.clone(),
                    spec: rp.spec.clone(),
                });
                host_declared_keys.entry(rp.host_id).or_default().insert(key);
            }

            let mut poisoned: BTreeSet<(String, String)> = BTreeSet::new();
            let mut poisoned_plugins: BTreeSet<String> = BTreeSet::new();
            for conflict in self.same_source_conflicts.borrow().values().flatten() {
                if conflict.panel_id == "*" {
                    poisoned_plugins.insert(conflict.plugin.clone());
                } else {
                    poisoned.insert((conflict.plugin.clone(), conflict.panel_id.clone()));
                }
                if seen_same_source.insert((
                    conflict.plugin.clone(),
                    conflict.panel_id.clone(),
                    conflict.message.clone(),
                )) {
                    all_conflicts.push(conflict.clone());
                }
            }

            let all_keys: BTreeSet<(String, String)> =
                decl_counts_by_key.keys().cloned().chain(runtime_by_key.keys().cloned()).collect();
            for (plugin, panel_id) in all_keys {
                let key = (plugin.clone(), panel_id.clone());
                let decl_count = decl_counts_by_key.get(&key).copied().unwrap_or(0);
                let rt_entries = runtime_by_key.get(&key);
                let rt_conflict = rt_entries.is_some_and(|entries| {
                    let mut seen_hosts = BTreeSet::new();
                    let first = &entries[0];
                    entries.iter().any(|entry| {
                        !seen_hosts.insert(entry.host_id)
                            || entry.spec != first.spec
                            || entry.source_root != first.source_root
                            || (entry.source_root.is_none() && entries.len() > 1)
                    })
                });
                let mixed_conflict = decl_count > 0 && rt_entries.is_some_and(|entries| !entries.is_empty());
                if decl_count > 1 || rt_conflict || mixed_conflict {
                    poisoned.insert(key);
                    let diag = PanelConflictDiagnostic {
                        code: "webserver.panel_conflict".to_string(),
                        plugin: plugin.clone(),
                        panel_id: panel_id.clone(),
                        message: format!(
                            "panel `{plugin}/{panel_id}` is declared by multiple distinct sources or mounts"
                        ),
                    };
                    cross_mount_conflicts.push(diag.clone());
                    all_conflicts.push(diag);
                }
            }

            for asset in assets.iter_mut() {
                let new_panels: Vec<PanelSpecV1> = if asset.integrity_error.is_some() {
                    Vec::new()
                } else if let Some(plugin) = asset.plugin.as_deref() {
                    if poisoned_plugins.contains(plugin) {
                        Vec::new()
                    } else {
                        asset
                            .declared_panels
                            .iter()
                            .filter(|p| !poisoned.contains(&(plugin.to_string(), p.panel_id.clone())))
                            .cloned()
                            .collect()
                    }
                } else {
                    asset.declared_panels.clone()
                };
                if asset.panels != new_panels {
                    asset.panels = new_panels;
                    asset.asset_epoch = self.alloc_id("epoch");
                }
            }

            let synced_hosts = self.synced_hosts.borrow();
            for rp in runtime_panels.iter_mut() {
                if let Some(bound_id) = rp.asset_id.as_deref() {
                    let bound_still_valid = assets.iter().any(|a| {
                        a.asset_id == bound_id
                            && a.plugin.as_deref() == Some(&rp.plugin)
                            && asset_matches_runtime_source(a, rp.host_id, rp.source_root.as_deref())
                            && asset_has_entry(a, &rp.spec.entry)
                    });
                    if !bound_still_valid {
                        rp.asset_id = None;
                    }
                }
                if rp.asset_id.is_none()
                    && let Some(asset) = assets.iter().find(|a| {
                        a.integrity_error.is_none()
                            && a.plugin.as_deref() == Some(&rp.plugin)
                            && asset_matches_runtime_source(a, rp.host_id, rp.source_root.as_deref())
                            && asset_has_entry(a, &rp.spec.entry)
                    })
                {
                    rp.asset_id = Some(asset.asset_id.clone());
                    rp.deferred_prefix = None;
                }
                let linked_bad = rp
                    .asset_id
                    .as_deref()
                    .and_then(|id| assets.iter().find(|a| a.asset_id == id))
                    .is_some_and(|a| a.integrity_error.is_some() || !asset_has_entry(a, &rp.spec.entry));
                let plugin_integrity_bad = assets.iter().any(|a| {
                    a.plugin.as_deref() == Some(&rp.plugin)
                        && asset_matches_runtime_source(a, rp.host_id, rp.source_root.as_deref())
                        && a.integrity_error.is_some()
                });
                let missing_backing =
                    rp.asset_id.is_none() && (rp.deferred_prefix.is_none() || synced_hosts.contains(&rp.host_id));
                let key_poisoned = poisoned_plugins.contains(&rp.plugin)
                    || poisoned.contains(&(rp.plugin.clone(), rp.spec.panel_id.clone()));
                rp.active = !linked_bad && !plugin_integrity_bad && !missing_backing && !key_poisoned;
            }
        }

        {
            let same_source = self.same_source_conflicts.borrow();
            let mut hosts = self.hosts.borrow_mut();
            hosts.retain(|_, weak_kernel| weak_kernel.strong_count() > 0);
            for (hid, weak_kernel) in hosts.iter() {
                let Some(kernel) = Kernel::from_weak(weak_kernel) else { continue };
                kernel.retain_problems(|p| !p.starts_with("webserver.panel_conflict: "));
                let mut seen_msgs: BTreeSet<String> = BTreeSet::new();
                if let Some(local) = same_source.get(hid) {
                    for c in local {
                        let line = format!("{}: {}", c.code, c.message);
                        if seen_msgs.insert(line.clone()) {
                            kernel.add_problem(line);
                        }
                    }
                }
                let keys = host_declared_keys.get(hid);
                for c in &cross_mount_conflicts {
                    if keys.is_some_and(|ks| ks.contains(&(c.plugin.clone(), c.panel_id.clone()))) {
                        let line = format!("{}: {}", c.code, c.message);
                        if seen_msgs.insert(line.clone()) {
                            kernel.add_problem(line);
                        }
                    }
                }
            }
        }

        *self.panel_conflicts.borrow_mut() = all_conflicts.clone();
        all_conflicts
    }

    /// Find a dynamic route handler matching `(method, path)` (exact match wins over `ANY`).
    pub fn match_route(&self, method: &str, path: &str) -> Option<RouteCallback> {
        let routes = self.routes.borrow();
        let upper = method.to_ascii_uppercase();
        routes
            .iter()
            .find(|r| r.path == path && r.method == upper)
            .or_else(|| routes.iter().find(|r| r.path == path && r.method == "ANY"))
            .map(|r| r.handler.clone())
    }

    /// Synchronize declarative `web = { dir }` mounts for one host from active plugin definitions and
    /// installed `mare-plugin.toml` manifests.
    pub fn sync_declarative_assets(
        &self,
        host_id: u64,
        session_id: Rc<RefCell<Option<String>>>,
        kernel: &Kernel,
        config: &serde_json::Value,
        include_packages: bool,
    ) {
        let before_assets = self.assets_signature();
        let before_panels = self.panels_signature();
        {
            let mut assets = self.assets.borrow_mut();
            for a in assets.iter_mut() {
                if a.declarative {
                    a.owners.remove(&host_id);
                }
            }
            assets.retain(|a| !(a.declarative && a.owners.is_empty()));
        }
        self.hosts.borrow_mut().insert(host_id, kernel.weak());
        self.same_source_conflicts.borrow_mut().remove(&host_id);

        let defs = kernel.plugin_defs();
        let active: BTreeSet<String> =
            kernel.plugin_tree().unwrap_or_default().into_iter().filter(|r| r.active()).map(|r| r.id).collect();
        let installed_pkgs = if include_packages { mare_plugin_manager::installed(config) } else { Vec::new() };
        let canon_pkgs: Vec<(&mare_plugin_manager::InstalledPackage, PathBuf)> =
            installed_pkgs.iter().filter_map(|p| dunce::canonicalize(&p.dir).ok().map(|canon| (p, canon))).collect();

        let mut candidates: Vec<DeclarativeCandidate> = Vec::new();
        let mut conflicts: Vec<PanelConflictDiagnostic> = Vec::new();
        let mut overridden_pkg_names: BTreeSet<String> = BTreeSet::new();

        for def in &defs {
            if !active.contains(&def.name) {
                continue;
            }
            if def.replaced == Some(Origin::Package) {
                overridden_pkg_names.insert(def.name.clone());
            }
            let Some(src_path) = def.source.path.as_deref() else { continue };
            let base_dir = if src_path.is_dir() {
                src_path
            } else if let Some(p) = src_path.parent() {
                p
            } else {
                continue;
            };
            let Ok(canon_base) = dunce::canonicalize(base_dir) else { continue };
            let owning_pkg = if def.source.origin == Origin::Package {
                canon_pkgs.iter().find(|(_, pdir)| canon_base.starts_with(pdir)).map(|(pkg, pdir)| (*pkg, pdir.clone()))
            } else {
                None
            };
            let default_prefix = format!("/plugins/{}", sanitize_prefix_segment(&def.name));

            if let Some(web) = &def.web {
                let target = base_dir.join(&web.dir);
                match canonicalize_asset_dir(&target, Some(base_dir)) {
                    Ok(canonical_dir) => {
                        let source_root = owning_pkg
                            .as_ref()
                            .filter(|(pkg, _)| pkg.name == def.name)
                            .map(|(_, pdir)| pdir.clone())
                            .unwrap_or_else(|| canon_base.clone());
                        candidates.push(DeclarativeCandidate {
                            source_root,
                            plugin_root: base_dir.to_path_buf(),
                            plugin_name: def.name.clone(),
                            default_prefix: default_prefix.clone(),
                            prefix: web.prefix.clone(),
                            logical_dir: safe_asset_display_dir(&canonical_dir, Some(base_dir), Path::new(&web.dir)),
                            canonical_dir,
                            index: web.index.clone(),
                            fallback: web.fallback.clone(),
                            build_manifest: web.build_manifest.clone(),
                            panels: web.panels.clone(),
                            package_name: owning_pkg.as_ref().map(|(pkg, _)| pkg.name.clone()),
                            from_lua: true,
                            lua_source_hash: def.source_hash,
                            def_revision: def.def_revision,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(plugin = %def.name, error = %err.public_message(), "declarative plugin web mount skipped");
                        kernel.add_problem(format!(
                            "plugin `{}` web mount skipped: {}",
                            def.name,
                            err.public_message()
                        ));
                    }
                }
            }

            // Active directory plugin may also carry `mare-plugin.toml` alongside `init.lua`.
            if owning_pkg.is_none()
                || canon_base != owning_pkg.as_ref().map(|(_, d)| d.as_path()).unwrap_or(Path::new(""))
            {
                match mare_plugin_manager::manifest(base_dir) {
                    Ok(Some(manifest)) => {
                        if let Some(web) = manifest.web {
                            let manifest_plugin = manifest.name.clone().unwrap_or_else(|| def.name.clone());
                            if manifest_plugin == def.name {
                                let target = base_dir.join(&web.dir);
                                match canonicalize_asset_dir(&target, Some(base_dir)) {
                                    Ok(canonical_dir) => {
                                        candidates.push(DeclarativeCandidate {
                                            source_root: canon_base.clone(),
                                            plugin_root: base_dir.to_path_buf(),
                                            plugin_name: manifest_plugin,
                                            default_prefix: default_prefix.clone(),
                                            prefix: web.prefix,
                                            logical_dir: safe_asset_display_dir(
                                                &canonical_dir,
                                                Some(base_dir),
                                                Path::new(&web.dir),
                                            ),
                                            canonical_dir,
                                            index: web.index,
                                            fallback: web.fallback,
                                            build_manifest: web.build_manifest,
                                            panels: web.panels,
                                            package_name: owning_pkg.as_ref().map(|(pkg, _)| pkg.name.clone()),
                                            from_lua: false,
                                            lua_source_hash: def.source_hash,
                                            def_revision: def.def_revision,
                                        });
                                    }
                                    Err(err) => {
                                        tracing::warn!(plugin = %def.name, error = %err.public_message(), "declarative plugin manifest web mount skipped");
                                        kernel.add_problem(format!(
                                            "plugin `{}` web mount skipped: {}",
                                            def.name,
                                            err.public_message()
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(plugin = %def.name, error = %err, "active plugin mare-plugin.toml invalid");
                        kernel.add_problem(format!("plugin `{}` mare-plugin.toml invalid: {err}", def.name));
                    }
                }
            }
        }

        for pkg in &installed_pkgs {
            if overridden_pkg_names.contains(&pkg.name) {
                continue;
            }
            let Ok(Some(manifest)) = mare_plugin_manager::manifest(&pkg.dir) else { continue };
            let Some(web) = manifest.web else { continue };
            let Ok(canon_pkg) = dunce::canonicalize(&pkg.dir) else { continue };
            let target = pkg.dir.join(&web.dir);
            match canonicalize_asset_dir(&target, Some(&pkg.dir)) {
                Ok(canonical_dir) => {
                    let matching_def = defs.iter().find(|d| {
                        active.contains(&d.name)
                            && d.source.origin == Origin::Package
                            && d.source
                                .path
                                .as_deref()
                                .and_then(|p| {
                                    dunce::canonicalize(if p.is_dir() { p } else { p.parent().unwrap_or(p) }).ok()
                                })
                                .is_some_and(|cd| cd == canon_pkg)
                    });
                    let (lua_source_hash, def_revision) = matching_def
                        .map(|d| (d.source_hash, d.def_revision))
                        .unwrap_or_else(|| (None, Kernel::current_def_revision()));
                    candidates.push(DeclarativeCandidate {
                        source_root: canon_pkg,
                        plugin_root: pkg.dir.clone(),
                        plugin_name: pkg.name.clone(),
                        default_prefix: format!("/packages/{}", sanitize_prefix_segment(&pkg.name)),
                        prefix: web.prefix,
                        logical_dir: safe_asset_display_dir(&canonical_dir, Some(&pkg.dir), Path::new(&web.dir)),
                        canonical_dir,
                        index: web.index,
                        fallback: web.fallback,
                        build_manifest: web.build_manifest,
                        panels: web.panels,
                        package_name: Some(pkg.name.clone()),
                        from_lua: false,
                        lua_source_hash,
                        def_revision,
                    });
                }
                Err(err) => {
                    tracing::warn!(package = %pkg.name, error = %err.public_message(), "declarative package web mount skipped");
                    kernel.add_problem(format!("package `{}` web mount skipped: {}", pkg.name, err.public_message()));
                }
            }
        }

        // Merge candidates sharing the exact same (source_root, plugin_name, canonical_dir).
        let merged = merge_same_source_candidates(candidates, &mut conflicts);
        for conflict in &conflicts {
            tracing::warn!(code = %conflict.code, plugin = %conflict.plugin, panel_id = %conflict.panel_id, "{}", conflict.message);
        }
        if !conflicts.is_empty() {
            self.same_source_conflicts.borrow_mut().insert(host_id, conflicts.clone());
        }

        mare_plugin_manager::ensure_integrity_cache(|| {
            let mut pkg_prov_cache: std::collections::HashMap<(String, Option<String>), Option<PackageProvenance>> =
                std::collections::HashMap::new();
            let mut dir_prov_cache: std::collections::HashMap<PathBuf, (Option<String>, Option<bool>)> =
                std::collections::HashMap::new();
            for mount in merged {
                let prefix = mount.prefix.unwrap_or(mount.default_prefix);
                let mut integrity_error = mount.build_manifest_conflict;
                let mut verified_index: Option<Arc<VerifiedAssetIndex>> = None;
                let mut source_commit: Option<String> = None;
                let mut manifest_release_tag: Option<String> = None;
                let mut verified_via_build_manifest = false;

                if integrity_error.is_none() {
                    if let Some(bm_rel) = mount.build_manifest.as_deref() {
                        match verify_build_manifest_and_index(
                            &mount.plugin_root,
                            &mount.canonical_dir,
                            bm_rel,
                            &mount.plugin_name,
                        ) {
                            Ok((bm, idx)) => {
                                source_commit = bm.source_commit;
                                manifest_release_tag = bm.release_tag;
                                verified_index = Some(Arc::new(idx));
                                verified_via_build_manifest = true;
                            }
                            Err(err) => {
                                integrity_error = Some(err);
                            }
                        }
                    } else if !mount.panels.is_empty() {
                        match index_dist_dir_unmanifested(&mount.canonical_dir) {
                            Ok(idx) => {
                                verified_index = Some(Arc::new(idx));
                            }
                            Err(err) => {
                                integrity_error = Some(err);
                            }
                        }
                    }
                }

                if let Some(err) = &integrity_error {
                    tracing::warn!(plugin = %mount.plugin_name, error = %err, "declarative web build verification failed");
                    kernel.add_problem(format!("plugin `{}` web integrity failed: {err}", mount.plugin_name));
                }

                let pkg_prov: Option<PackageProvenance> = mount.package_name.as_deref().and_then(|pname| {
                    let key = (pname.to_string(), manifest_release_tag.clone());
                    pkg_prov_cache
                        .entry(key)
                        .or_insert_with(|| {
                            mare_plugin_manager::package_provenance(config, pname, manifest_release_tag.as_deref())
                        })
                        .clone()
                });

                let (
                    content_hash,
                    content_hash_status,
                    commit,
                    locked_commit,
                    branch,
                    local,
                    dirty,
                    release_tag,
                    tag_ver,
                ) = if let Some(prov) = pkg_prov {
                    let rt = if prov.tag_verification == TagVerification::Verified {
                        manifest_release_tag.clone()
                    } else {
                        None
                    };
                    (
                        prov.content_hash,
                        prov.content_hash_status,
                        prov.commit,
                        prov.locked_commit,
                        prov.branch,
                        Some(prov.local),
                        prov.dirty,
                        rt,
                        prov.tag_verification,
                    )
                } else {
                    let (commit, dirty) = dir_prov_cache
                        .entry(mount.plugin_root.clone())
                        .or_insert_with(|| mare_plugin_manager::dir_git_provenance(&mount.plugin_root))
                        .clone();
                    (
                        None,
                        ContentHashStatus::Absent,
                        commit,
                        None,
                        None,
                        Some(true),
                        dirty,
                        None,
                        TagVerification::NotRequested,
                    )
                };

                let provenance_status = compute_provenance_status(
                    integrity_error.is_some(),
                    content_hash_status,
                    commit.as_deref(),
                    locked_commit.as_deref(),
                    local,
                    dirty,
                    verified_via_build_manifest,
                    source_commit.as_deref(),
                    tag_ver,
                );

                // Check every declared panel entry exists in verified_index when indexed.
                let mut panels = mount.panels;
                if integrity_error.is_some() {
                    panels.clear();
                } else if let Some(idx) = &verified_index {
                    panels.retain(|p| {
                        if idx.files.contains_key(&p.entry) {
                            true
                        } else {
                            let msg = format!(
                                "plugin `{}` panel `{}` entry `{}` missing from verified dist",
                                mount.plugin_name, p.panel_id, p.entry
                            );
                            tracing::warn!("{msg}");
                            kernel.add_problem(msg);
                            false
                        }
                    });
                }

                let Ok(norm_prefix) = normalize_asset_prefix(&prefix) else {
                    kernel.add_problem(format!("plugin `{}` has invalid web prefix `{prefix}`", mount.plugin_name));
                    continue;
                };
                if let Err(err) = self.insert_registered_asset(PreparedMountRegistration {
                    prefix: norm_prefix,
                    canonical_dir: mount.canonical_dir,
                    logical_dir: mount.logical_dir,
                    index: mount.index.as_deref(),
                    fallback: mount.fallback.as_deref(),
                    host_id,
                    owner_session_id: session_id.clone(),
                    plugin: Some(mount.plugin_name.clone()),
                    declarative: true,
                    source_root: Some(mount.source_root),
                    from_lua: mount.from_lua,
                    lua_source_hash: mount.lua_source_hash,
                    def_revision: mount.def_revision,
                    verified_index,
                    security_panel_entries: mount.security_panel_entries,
                    declared_panels: panels.clone(),
                    panels,
                    content_hash,
                    content_hash_status,
                    commit,
                    locked_commit,
                    branch,
                    local,
                    dirty,
                    source_commit,
                    release_tag,
                    provenance_status,
                    integrity_error,
                }) {
                    tracing::warn!(plugin = %mount.plugin_name, error = %err.public_message(), "declarative web mount skipped");
                    kernel.add_problem(format!(
                        "plugin `{}` web mount skipped: {}",
                        mount.plugin_name,
                        err.public_message()
                    ));
                }
            }
        });

        self.synced_hosts.borrow_mut().insert(host_id);
        let active_conflicts = self.reconcile_global_panels();
        for conflict in active_conflicts {
            tracing::warn!(
                code = %conflict.code,
                plugin = %conflict.plugin,
                panel_id = %conflict.panel_id,
                "{}",
                conflict.message
            );
        }
        self.notify_changes_if_needed(&before_assets, &before_panels, "reload");
    }
}

fn declarative_mount_matches_exactly(
    existing: &RegisteredAsset,
    input: &PreparedMountRegistration<'_>,
    index: &str,
    fallback: &Option<String>,
    dist_digest: &Option<String>,
) -> bool {
    existing.canonical_dir == input.canonical_dir
        && existing.logical_dir == input.logical_dir
        && existing.index == index
        && existing.fallback == *fallback
        && existing.dist_digest == *dist_digest
        && existing.security_panel_entries == input.security_panel_entries
        && existing.declared_panels == input.declared_panels
        && existing.content_hash == input.content_hash
        && existing.content_hash_status == input.content_hash_status
        && existing.commit == input.commit
        && existing.locked_commit == input.locked_commit
        && existing.branch == input.branch
        && existing.local == input.local
        && existing.dirty == input.dirty
        && existing.source_commit == input.source_commit
        && existing.release_tag == input.release_tag
        && existing.provenance_status == input.provenance_status
        && existing.integrity_error == input.integrity_error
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

struct DeclarativeCandidate {
    source_root: PathBuf,
    plugin_root: PathBuf,
    plugin_name: String,
    default_prefix: String,
    prefix: Option<String>,
    logical_dir: String,
    canonical_dir: PathBuf,
    index: Option<String>,
    fallback: Option<String>,
    build_manifest: Option<String>,
    panels: Vec<PanelSpecV1>,
    package_name: Option<String>,
    from_lua: bool,
    lua_source_hash: Option<[u8; 32]>,
    def_revision: u64,
}

struct MergedMount {
    source_root: PathBuf,
    plugin_root: PathBuf,
    plugin_name: String,
    default_prefix: String,
    prefix: Option<String>,
    logical_dir: String,
    canonical_dir: PathBuf,
    index: Option<String>,
    fallback: Option<String>,
    build_manifest: Option<String>,
    build_manifest_conflict: Option<String>,
    security_panel_entries: BTreeSet<String>,
    panels: Vec<PanelSpecV1>,
    package_name: Option<String>,
    from_lua: bool,
    lua_source_hash: Option<[u8; 32]>,
    def_revision: u64,
}

fn merge_same_source_candidates(
    candidates: Vec<DeclarativeCandidate>,
    conflicts: &mut Vec<PanelConflictDiagnostic>,
) -> Vec<MergedMount> {
    let mut grouped: BTreeMap<(PathBuf, String, PathBuf), Vec<DeclarativeCandidate>> = BTreeMap::new();
    for c in candidates {
        grouped.entry((c.source_root.clone(), c.plugin_name.clone(), c.canonical_dir.clone())).or_default().push(c);
    }
    let mut out = Vec::with_capacity(grouped.len());
    for (_, mut group) in grouped {
        // Put Lua declaration first when both exist on the same source.
        group.sort_by_key(|c| !c.from_lua);
        let first = group.remove(0);
        let mut security_panel_entries: BTreeSet<String> = first.panels.iter().map(|p| p.entry.clone()).collect();
        let mut merged = MergedMount {
            source_root: first.source_root,
            plugin_root: first.plugin_root,
            plugin_name: first.plugin_name,
            default_prefix: first.default_prefix,
            prefix: first.prefix,
            logical_dir: first.logical_dir,
            canonical_dir: first.canonical_dir,
            index: first.index,
            fallback: first.fallback,
            build_manifest: first.build_manifest,
            build_manifest_conflict: None,
            security_panel_entries: BTreeSet::new(),
            panels: Vec::new(),
            package_name: first.package_name,
            from_lua: first.from_lua,
            lua_source_hash: first.lua_source_hash,
            def_revision: first.def_revision,
        };
        let mut panels_by_id: BTreeMap<String, Option<PanelSpecV1>> = BTreeMap::new();
        for p in first.panels {
            panels_by_id.insert(p.panel_id.clone(), Some(p));
        }

        for other in group {
            merged.from_lua |= other.from_lua;
            if merged.lua_source_hash.is_none() {
                merged.lua_source_hash = other.lua_source_hash;
            }
            merged.def_revision = merged.def_revision.max(other.def_revision);
            for p in &other.panels {
                security_panel_entries.insert(p.entry.clone());
            }
            if merged.prefix.is_none() {
                merged.prefix = other.prefix;
            }
            if merged.index.is_none() {
                merged.index = other.index;
            }
            if merged.fallback.is_none() {
                merged.fallback = other.fallback;
            }
            if merged.package_name.is_none() {
                merged.package_name = other.package_name;
            }
            match (&merged.build_manifest, &other.build_manifest) {
                (None, Some(bm)) => merged.build_manifest = Some(bm.clone()),
                (Some(a), Some(b)) if a != b => {
                    let msg = format!(
                        "plugin `{}` has conflicting build_manifest declarations (`{a}` vs `{b}`)",
                        merged.plugin_name
                    );
                    merged.build_manifest_conflict = Some(msg.clone());
                    conflicts.push(PanelConflictDiagnostic {
                        code: "webserver.panel_conflict".to_string(),
                        plugin: merged.plugin_name.clone(),
                        panel_id: "*".to_string(),
                        message: msg,
                    });
                }
                _ => {}
            }
            for p in other.panels {
                match panels_by_id.get(&p.panel_id) {
                    None => {
                        panels_by_id.insert(p.panel_id.clone(), Some(p));
                    }
                    Some(Some(existing)) if *existing == p => {}
                    Some(_) => {
                        panels_by_id.insert(p.panel_id.clone(), None);
                        conflicts.push(PanelConflictDiagnostic {
                            code: "webserver.panel_conflict".to_string(),
                            plugin: merged.plugin_name.clone(),
                            panel_id: p.panel_id.clone(),
                            message: format!(
                                "panel `{}/{}` has conflicting normalized specifications from the same source",
                                merged.plugin_name, p.panel_id
                            ),
                        });
                    }
                }
            }
        }
        merged.security_panel_entries = security_panel_entries;
        merged.panels = panels_by_id.into_values().flatten().collect();
        out.push(merged);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn compute_provenance_status(
    has_integrity_error: bool,
    content_hash_status: ContentHashStatus,
    commit: Option<&str>,
    locked_commit: Option<&str>,
    local: Option<bool>,
    dirty: Option<bool>,
    verified_via_build_manifest: bool,
    source_commit: Option<&str>,
    tag_verification: TagVerification,
) -> ProvenanceStatus {
    if has_integrity_error
        || content_hash_status == ContentHashStatus::Mismatch
        || tag_verification == TagVerification::Mismatch
        || (commit.is_some() && locked_commit.is_some() && commit != locked_commit)
    {
        return ProvenanceStatus::Mismatch;
    }
    if local == Some(true) || dirty == Some(true) {
        return ProvenanceStatus::LocalDev;
    }
    if verified_via_build_manifest
        && commit.is_some()
        && commit == locked_commit
        && dirty == Some(false)
        && content_hash_status == ContentHashStatus::Matched
    {
        if source_commit.is_some() && tag_verification == TagVerification::Verified {
            return ProvenanceStatus::ReleaseVerified;
        }
        return ProvenanceStatus::CommitPin;
    }
    if verified_via_build_manifest
        && commit.is_some()
        && commit == locked_commit
        && dirty == Some(false)
        && content_hash_status == ContentHashStatus::Absent
    {
        return ProvenanceStatus::CommitPin;
    }
    ProvenanceStatus::Unverified
}

/// Sendable static asset lookup descriptor captured from the registered mount on the LocalSet.
#[derive(Debug, Clone)]
pub enum PreparedAsset {
    VerifiedSnapshot {
        asset_id: String,
        asset_epoch: String,
        dist_digest: Option<String>,
        panel_entries: BTreeSet<String>,
        content_type: &'static str,
        content_length: u64,
        etag: String,
        cache_control: &'static str,
        is_panel_entry: bool,
        bytes: bytes::Bytes,
        gzip_cache: Arc<std::sync::OnceLock<Option<bytes::Bytes>>>,
        head_only: bool,
    },
    DiskLookup {
        asset_id: String,
        asset_epoch: String,
        dist_digest: Option<String>,
        canonical_dir: PathBuf,
        index: String,
        fallback: Option<String>,
        rel_decoded: String,
        safe_rel: PathBuf,
        panel_entries: BTreeSet<String>,
        head_only: bool,
    },
}

impl PreparedAsset {
    pub fn asset_id(&self) -> &str {
        match self {
            Self::VerifiedSnapshot { asset_id, .. } | Self::DiskLookup { asset_id, .. } => asset_id,
        }
    }

    pub fn asset_epoch(&self) -> &str {
        match self {
            Self::VerifiedSnapshot { asset_epoch, .. } | Self::DiskLookup { asset_epoch, .. } => asset_epoch,
        }
    }

    pub fn dist_digest(&self) -> Option<&str> {
        match self {
            Self::VerifiedSnapshot { dist_digest, .. } | Self::DiskLookup { dist_digest, .. } => dist_digest.as_deref(),
        }
    }

    pub fn panel_entries(&self) -> &BTreeSet<String> {
        match self {
            Self::VerifiedSnapshot { panel_entries, .. } | Self::DiskLookup { panel_entries, .. } => panel_entries,
        }
    }

    /// For verified snapshots whose gzip cache has already been populated, returns `Some(true)` if
    /// gzip shrunk the payload, `Some(false)` if incompressible, or `None` when not yet evaluated.
    pub fn gzip_cached(&self) -> Option<bool> {
        match self {
            Self::VerifiedSnapshot { gzip_cache, .. } => gzip_cache.get().map(|opt| opt.is_some()),
            Self::DiskLookup { .. } => None,
        }
    }
}

/// Resolve the filesystem path, permissions, file type, size limit, and (for `GET`) file bytes
/// for a [`PreparedAsset`] on a blocking thread.
pub fn resolve_prepared_asset(prepared: PreparedAsset) -> AssetResolve {
    resolve_prepared_asset_with(prepared, false, |_| false, false)
}

/// Resolve a [`PreparedAsset`] with optional `If-None-Match` short-circuiting and gzip caching,
/// avoiding byte copies on `HEAD` / `304 Not Modified` and reusing shared `Bytes` snapshots.
pub fn resolve_prepared_asset_with(
    prepared: PreparedAsset,
    has_if_none_match: bool,
    etag_matches: impl FnOnce(&str) -> bool,
    accept_gzip: bool,
) -> AssetResolve {
    use std::io::{Read, Seek, SeekFrom};

    match prepared {
        PreparedAsset::VerifiedSnapshot {
            content_type,
            content_length,
            etag,
            dist_digest,
            cache_control,
            is_panel_entry,
            bytes,
            gzip_cache,
            head_only,
            ..
        } => {
            if head_only || (has_if_none_match && etag_matches(&etag)) {
                return AssetResolve::File {
                    content_type,
                    content_length,
                    etag,
                    dist_digest,
                    cache_control,
                    is_panel_entry,
                    bytes: bytes::Bytes::new(),
                    content_encoding: None,
                    head_only,
                };
            }
            let gzip_bytes = if accept_gzip && crate::web_assets::is_compressible_content_type(content_type) {
                gzip_cache.get_or_init(|| crate::web_assets::compress_gzip_if_smaller(&bytes)).clone()
            } else {
                None
            };
            let (body_bytes, content_encoding) = match gzip_bytes {
                Some(gz) => (gz, Some("gzip")),
                None => (bytes, None),
            };
            AssetResolve::File {
                content_type,
                content_length,
                etag,
                dist_digest,
                cache_control,
                is_panel_entry,
                bytes: body_bytes,
                content_encoding,
                head_only,
            }
        }
        PreparedAsset::DiskLookup {
            canonical_dir,
            index,
            fallback,
            rel_decoded,
            safe_rel,
            panel_entries,
            head_only,
            dist_digest,
            ..
        } => {
            let mut target = canonical_dir.join(&safe_rel);
            if target.is_dir() {
                target = target.join(&index);
            }
            let resolved = match dunce::canonicalize(&target) {
                Ok(canon) if canon.starts_with(&canonical_dir) && canon.is_file() => Some(canon),
                _ => None,
            };
            let (final_path, used_fallback) = match resolved {
                Some(p) => (p, false),
                None => {
                    let last_seg = rel_decoded.rsplit('/').next().unwrap_or("");
                    let allow_fallback = fallback.as_ref().filter(|_| !last_seg.contains('.'));
                    if let Some(fb) = allow_fallback
                        && let Some(fb_rel) = safe_relative_subpath(fb)
                        && let Ok(canon) = dunce::canonicalize(canonical_dir.join(fb_rel))
                        && canon.starts_with(&canonical_dir)
                        && canon.is_file()
                    {
                        (canon, true)
                    } else {
                        return AssetResolve::NotFound;
                    }
                }
            };
            let Ok(mut file) = std::fs::File::open(&final_path) else {
                return AssetResolve::NotFound;
            };
            let Ok(meta) = file.metadata() else {
                return AssetResolve::NotFound;
            };
            if !meta.is_file() {
                return AssetResolve::NotFound;
            }
            if meta.len() > MAX_STATIC_FILE_BYTES {
                return AssetResolve::TooLarge;
            }

            let content_type = content_type_for(&final_path);
            let rel_norm = path_to_forward_slash_rel(&final_path, &canonical_dir).unwrap_or_default();
            let requested_rel = safe_rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let is_panel_entry = panel_entries.contains(&rel_norm) || panel_entries.contains(&requested_rel);
            let is_html = content_type == "text/html; charset=utf-8";
            let cache_control = if used_fallback || is_html || is_panel_entry {
                AssetCachePolicy::NoStore.as_header_value()
            } else {
                AssetCachePolicy::PrivateNoCache.as_header_value()
            };

            if head_only {
                let Ok((raw_sha, content_length)) = stream_file_sha256(&mut file, MAX_STATIC_FILE_BYTES) else {
                    return AssetResolve::TooLarge;
                };
                let (_, etag) = strong_etag_from_raw(&raw_sha);
                return AssetResolve::File {
                    content_type,
                    content_length,
                    etag,
                    dist_digest,
                    cache_control,
                    is_panel_entry,
                    bytes: bytes::Bytes::new(),
                    content_encoding: None,
                    head_only: true,
                };
            }
            if has_if_none_match {
                let Ok((raw_sha, content_length)) = stream_file_sha256(&mut file, MAX_STATIC_FILE_BYTES) else {
                    return AssetResolve::TooLarge;
                };
                let (_, etag) = strong_etag_from_raw(&raw_sha);
                if etag_matches(&etag) {
                    return AssetResolve::File {
                        content_type,
                        content_length,
                        etag,
                        dist_digest,
                        cache_control,
                        is_panel_entry,
                        bytes: bytes::Bytes::new(),
                        content_encoding: None,
                        head_only: false,
                    };
                }
                if file.seek(SeekFrom::Start(0)).is_err() {
                    return AssetResolve::NotFound;
                }
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            if file.take(MAX_STATIC_FILE_BYTES + 1).read_to_end(&mut bytes).is_err() {
                return AssetResolve::NotFound;
            }
            if bytes.len() as u64 > MAX_STATIC_FILE_BYTES {
                return AssetResolve::TooLarge;
            }
            let raw_sha: [u8; 32] = Sha256::digest(&bytes).into();
            let (_, etag) = strong_etag_from_raw(&raw_sha);
            let content_length = bytes.len() as u64;
            let gzip_bytes = if accept_gzip && crate::web_assets::is_compressible_content_type(content_type) {
                crate::web_assets::compress_gzip_if_smaller(&bytes)
            } else {
                None
            };
            let (body_bytes, content_encoding) = match gzip_bytes {
                Some(gz) => (gz, Some("gzip")),
                None => (bytes::Bytes::from(bytes), None),
            };
            AssetResolve::File {
                content_type,
                content_length,
                etag,
                dist_digest,
                cache_control,
                is_panel_entry,
                bytes: body_bytes,
                content_encoding,
                head_only: false,
            }
        }
    }
}

impl WebRegistry {
    /// Validate mount prefix, reserved immutable namespace, HTTP method, and decoded relative path.
    pub fn prepare_asset_lookup(&self, method: &str, req_path: &str) -> Result<PreparedAsset, Box<AssetResolve>> {
        let head_only = method.eq_ignore_ascii_case("HEAD");
        let is_get_or_head = head_only || method.eq_ignore_ascii_case("GET");

        if req_path == MARE_RESERVED_NAMESPACE || req_path.starts_with(&format!("{MARE_RESERVED_NAMESPACE}/")) {
            let Some(rest) = req_path.strip_prefix(MARE_ASSETS_V1_PREFIX) else {
                return Err(Box::new(AssetResolve::NotMatched));
            };
            if !is_get_or_head {
                return Err(Box::new(AssetResolve::MethodNotAllowed));
            }
            let Some((dist_hex, raw_rel)) = rest.split_once('/') else {
                return Err(Box::new(AssetResolve::NotFound));
            };
            let decoded_rel = match percent_decode_path(raw_rel) {
                Ok(s) => s,
                Err(msg) => return Err(Box::new(AssetResolve::BadRequest(msg))),
            };
            let rel_path = match validate_normalized_relative_path(&decoded_rel) {
                Ok(p) => p,
                Err(_) => return Err(Box::new(AssetResolve::BadRequest("invalid immutable asset path"))),
            };
            if !is_valid_sha256_hex(dist_hex) {
                return Err(Box::new(AssetResolve::NotFound));
            }
            let assets = self.assets.borrow();
            let Some((mount, entry)) = assets.iter().find_map(|a| {
                if a.integrity_error.is_some() {
                    return None;
                }
                a.verified_index
                    .as_ref()
                    .filter(|idx| idx.dist_hex == dist_hex)
                    .and_then(|idx| idx.files.get(&rel_path).map(|e| (a, e)))
            }) else {
                return Err(Box::new(AssetResolve::NotFound));
            };
            let mut panel_entries = BTreeSet::new();
            for a in assets.iter().filter(|a| {
                a.integrity_error.is_none() && a.verified_index.as_ref().is_some_and(|idx| idx.dist_hex == dist_hex)
            }) {
                panel_entries.extend(a.security_panel_entries.iter().cloned());
                panel_entries.extend(self.runtime_panel_entries_for_asset(a));
            }
            let is_panel_entry = panel_entries.contains(&entry.path);
            let is_html = entry.content_type == "text/html; charset=utf-8";
            let cache_control = if is_html || is_panel_entry {
                AssetCachePolicy::NoStore.as_header_value()
            } else {
                AssetCachePolicy::PrivateImmutable.as_header_value()
            };
            return Ok(PreparedAsset::VerifiedSnapshot {
                asset_id: mount.asset_id.clone(),
                asset_epoch: mount.asset_epoch.clone(),
                dist_digest: mount.dist_digest.clone(),
                panel_entries,
                content_type: entry.content_type,
                content_length: entry.size,
                etag: entry.etag.clone(),
                cache_control,
                is_panel_entry,
                bytes: entry.bytes.clone(),
                gzip_cache: entry.gzip_bytes.clone(),
                head_only,
            });
        }

        let mount = {
            let assets = self.assets.borrow();
            assets.iter().filter(|a| prefix_matches(&a.prefix, req_path)).max_by_key(|a| a.prefix.len()).cloned()
        };
        let Some(mount) = mount else { return Err(Box::new(AssetResolve::NotMatched)) };
        if !is_get_or_head {
            return Err(Box::new(AssetResolve::MethodNotAllowed));
        }
        if mount.integrity_error.is_some() {
            return Err(Box::new(AssetResolve::NotFound));
        }
        let rel_raw = strip_mount_prefix(&mount.prefix, req_path);
        let rel_decoded = match percent_decode_path(rel_raw) {
            Ok(s) => s,
            Err(msg) => return Err(Box::new(AssetResolve::BadRequest(msg))),
        };
        let candidate_rel = if rel_decoded.is_empty() || rel_decoded.ends_with('/') {
            format!("{rel_decoded}{}", mount.index)
        } else {
            rel_decoded.clone()
        };
        let safe_rel = match safe_relative_subpath(&candidate_rel) {
            Some(p) => p,
            None => return Err(Box::new(AssetResolve::BadRequest("invalid asset path"))),
        };
        let mut panel_entries = mount.security_panel_entries.clone();
        panel_entries.extend(self.runtime_panel_entries_for_asset(&mount));

        if let Some(idx) = &mount.verified_index {
            let rel_key = safe_rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let dir_index_key = format!("{rel_key}/{}", mount.index);
            let direct = idx.files.get(&rel_key).or_else(|| idx.files.get(&dir_index_key));
            let (entry, used_fallback) = match direct {
                Some(e) => (e, false),
                None => {
                    let last_seg = rel_decoded.rsplit('/').next().unwrap_or("");
                    let allow_fallback = mount.fallback.as_ref().filter(|_| !last_seg.contains('.'));
                    if let Some(fb) = allow_fallback
                        && let Some(fb_rel) = safe_relative_subpath(fb)
                        && let Some(fb_entry) = idx.files.get(
                            &fb_rel
                                .components()
                                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                .collect::<Vec<_>>()
                                .join("/"),
                        )
                    {
                        (fb_entry, true)
                    } else {
                        return Err(Box::new(AssetResolve::NotFound));
                    }
                }
            };
            let is_panel_entry = panel_entries.contains(&entry.path);
            let is_html = entry.content_type == "text/html; charset=utf-8";
            let cache_control = if used_fallback || is_html || is_panel_entry {
                AssetCachePolicy::NoStore.as_header_value()
            } else {
                AssetCachePolicy::PrivateNoCache.as_header_value()
            };
            return Ok(PreparedAsset::VerifiedSnapshot {
                asset_id: mount.asset_id,
                asset_epoch: mount.asset_epoch,
                dist_digest: mount.dist_digest,
                panel_entries,
                content_type: entry.content_type,
                content_length: entry.size,
                etag: entry.etag.clone(),
                cache_control,
                is_panel_entry,
                bytes: entry.bytes.clone(),
                gzip_cache: entry.gzip_bytes.clone(),
                head_only,
            });
        }

        Ok(PreparedAsset::DiskLookup {
            asset_id: mount.asset_id,
            asset_epoch: mount.asset_epoch,
            dist_digest: mount.dist_digest,
            canonical_dir: mount.canonical_dir,
            index: mount.index,
            fallback: mount.fallback,
            rel_decoded,
            safe_rel,
            panel_entries,
            head_only,
        })
    }

    /// Verify on the LocalSet that `(expected_asset_id, expected_asset_epoch, expected_dist_digest,
    /// expected_panel_entries)` still matches the active winning mount and panel security
    /// classification for `req_path`.
    pub fn asset_still_active(
        &self,
        req_path: &str,
        expected_asset_id: &str,
        expected_asset_epoch: &str,
        expected_dist_digest: Option<&str>,
        expected_panel_entries: &BTreeSet<String>,
    ) -> bool {
        let assets = self.assets.borrow();
        if let Some(rest) = req_path.strip_prefix(MARE_ASSETS_V1_PREFIX) {
            let Some((dist_hex, _)) = rest.split_once('/') else {
                return false;
            };
            let mount_ok = assets.iter().any(|a| {
                a.asset_id == expected_asset_id
                    && a.asset_epoch == expected_asset_epoch
                    && a.dist_digest.as_deref() == expected_dist_digest
                    && a.integrity_error.is_none()
                    && a.verified_index.as_ref().is_some_and(|idx| idx.dist_hex == dist_hex)
            });
            if !mount_ok {
                return false;
            }
            let mut current_panel_entries = BTreeSet::new();
            for a in assets.iter().filter(|a| {
                a.integrity_error.is_none() && a.verified_index.as_ref().is_some_and(|idx| idx.dist_hex == dist_hex)
            }) {
                current_panel_entries.extend(a.security_panel_entries.iter().cloned());
                current_panel_entries.extend(self.runtime_panel_entries_for_asset(a));
            }
            return current_panel_entries == *expected_panel_entries;
        }
        assets.iter().filter(|a| prefix_matches(&a.prefix, req_path)).max_by_key(|a| a.prefix.len()).is_some_and(|a| {
            if !(a.asset_id == expected_asset_id
                && a.asset_epoch == expected_asset_epoch
                && a.dist_digest.as_deref() == expected_dist_digest
                && a.integrity_error.is_none())
            {
                return false;
            }
            let mut current_panel_entries = a.security_panel_entries.clone();
            current_panel_entries.extend(self.runtime_panel_entries_for_asset(a));
            current_panel_entries == *expected_panel_entries
        })
    }

    /// Resolve a static asset HTTP request against registered mounts (longest prefix wins).
    #[cfg(any(test, feature = "test-support"))]
    pub fn resolve_asset(&self, method: &str, req_path: &str) -> AssetResolve {
        match self.prepare_asset_lookup(method, req_path) {
            Ok(prepared) => resolve_prepared_asset(prepared),
            Err(early) => *early,
        }
    }
}

fn service_err(code: &str, message: impl Into<String>) -> ServiceCallError {
    ServiceCallError::Coded(ErrorValue { code: format!("webserver.{code}"), message: message.into(), data: None })
}

fn is_reserved_namespace(path: &str) -> bool {
    path == MARE_RESERVED_NAMESPACE || path.starts_with(&format!("{MARE_RESERVED_NAMESPACE}/"))
}

fn normalize_route_method(raw: &str) -> Result<String, ServiceCallError> {
    let up = raw.trim().to_ascii_uppercase();
    if ALLOWED_METHODS.contains(&up.as_str()) {
        Ok(up)
    } else {
        Err(service_err("invalid_route", format!("unsupported HTTP method `{raw}`")))
    }
}

fn normalize_route_path(raw: &str) -> Result<String, ServiceCallError> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.contains(['?', '#', '\\']) || trimmed.contains('\0') {
        return Err(service_err("invalid_route", format!("invalid route path `{raw}`")));
    }
    if RESERVED_PATHS.contains(&trimmed) || is_reserved_namespace(trimmed) {
        return Err(service_err("invalid_route", format!("route path `{trimmed}` is reserved")));
    }
    Ok(trimmed.to_string())
}

fn normalize_asset_prefix(raw: &str) -> Result<String, ServiceCallError> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/')
        || trimmed.contains(['?', '#', '\\'])
        || trimmed.contains('\0')
        || trimmed.contains("..")
    {
        return Err(service_err("invalid_asset_dir", format!("invalid asset prefix `{raw}`")));
    }
    let normalized = if trimmed.len() > 1 { trimmed.trim_end_matches('/') } else { "/" };
    if RESERVED_PATHS.contains(&normalized) || is_reserved_namespace(normalized) {
        return Err(service_err("invalid_asset_dir", format!("asset prefix `{normalized}` is reserved")));
    }
    Ok(normalized.to_string())
}

fn sanitize_prefix_segment(name: &str) -> String {
    name.trim_matches('/').replace('/', "-")
}

fn canonicalize_asset_dir(dir: &Path, root_guard: Option<&Path>) -> Result<PathBuf, ServiceCallError> {
    let canon_dir = dunce::canonicalize(dir)
        .map_err(|e| service_err("invalid_asset_dir", format!("cannot resolve {}: {e}", dir.display())))?;
    if !canon_dir.is_dir() {
        return Err(service_err("invalid_asset_dir", format!("{} is not a directory", dir.display())));
    }
    if let Some(root) = root_guard {
        let canon_root = dunce::canonicalize(root)
            .map_err(|e| service_err("invalid_asset_dir", format!("cannot resolve root {}: {e}", root.display())))?;
        if !canon_dir.starts_with(&canon_root) {
            return Err(service_err("invalid_asset_dir", format!("{} escapes its plugin root", dir.display())));
        }
    }
    Ok(canon_dir)
}

fn normalize_rel_file(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    safe_relative_subpath(trimmed)?;
    Some(trimmed.to_string())
}

fn prefix_matches(prefix: &str, req_path: &str) -> bool {
    if prefix == "/" {
        return req_path.starts_with('/');
    }
    req_path == prefix || req_path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
}

fn strip_mount_prefix<'a>(prefix: &str, req_path: &'a str) -> &'a str {
    if prefix == "/" {
        req_path.strip_prefix('/').unwrap_or(req_path)
    } else {
        req_path.strip_prefix(prefix).unwrap_or("").trim_start_matches('/')
    }
}

fn percent_decode_path(raw: &str) -> Result<String, &'static str> {
    if raw.contains('\\') || raw.contains('\0') {
        return Err("illegal path character");
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("malformed percent-encoding");
            }
            let hi = (bytes[i + 1] as char).to_digit(16).ok_or("malformed percent-encoding")?;
            let lo = (bytes[i + 2] as char).to_digit(16).ok_or("malformed percent-encoding")?;
            let byte = ((hi << 4) | lo) as u8;
            if byte == 0 || byte == b'\\' {
                return Err("illegal decoded byte");
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid utf-8 in path")
}

fn safe_relative_subpath(rel: &str) -> Option<PathBuf> {
    if rel.is_empty()
        || rel.contains('\\')
        || rel.contains(':')
        || rel.chars().any(|c| c.is_control())
        || rel.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir | Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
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

fn path_to_forward_slash_rel(path: &Path, base: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(seg) => out.push(seg.to_str()?.to_string()),
            _ => return None,
        }
    }
    (!out.is_empty()).then(|| out.join("/"))
}

fn safe_asset_display_dir(canonical_dir: &Path, logical_root: Option<&Path>, fallback_input: &Path) -> String {
    if let Some(root) = logical_root {
        let canon_root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if canonical_dir == canon_root {
            return ".".to_string();
        }
        if let Some(rel) = path_to_forward_slash_rel(canonical_dir, &canon_root) {
            return rel;
        }
    }
    if !fallback_input.is_absolute() {
        let mut parts = Vec::new();
        let mut valid = true;
        for comp in fallback_input.components() {
            match comp {
                Component::Normal(seg) => {
                    if let Some(s) = seg.to_str() {
                        parts.push(s.to_string());
                    } else {
                        valid = false;
                        break;
                    }
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            return if parts.is_empty() { ".".to_string() } else { parts.join("/") };
        }
    }
    canonical_dir.file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or(".").to_string()
}

fn asset_matches_runtime_source(asset: &RegisteredAsset, host_id: u64, source_root: Option<&Path>) -> bool {
    if asset.owners.contains(&host_id) {
        return true;
    }
    match (source_root, asset.source_root.as_deref()) {
        (Some(sr), Some(asr)) => sr == asr,
        _ => false,
    }
}

fn asset_has_entry(asset: &RegisteredAsset, entry: &str) -> bool {
    let Some(norm_entry) = normalize_rel_file(entry) else { return false };
    if let Some(idx) = &asset.verified_index {
        idx.files.contains_key(&norm_entry)
    } else {
        verify_disk_entry(&asset.canonical_dir, &norm_entry)
    }
}

fn find_asset_for_runtime_panel<'a>(
    assets: &'a [RegisteredAsset],
    rp: &RegisteredRuntimePanel,
) -> Option<&'a RegisteredAsset> {
    rp.asset_id
        .as_deref()
        .and_then(|id| {
            assets.iter().find(|a| {
                a.asset_id == id
                    && a.plugin.as_deref() == Some(&rp.plugin)
                    && asset_matches_runtime_source(a, rp.host_id, rp.source_root.as_deref())
                    && a.integrity_error.is_none()
                    && asset_has_entry(a, &rp.spec.entry)
            })
        })
        .or_else(|| {
            assets.iter().find(|a| {
                a.plugin.as_deref() == Some(&rp.plugin)
                    && asset_matches_runtime_source(a, rp.host_id, rp.source_root.as_deref())
                    && a.integrity_error.is_none()
                    && asset_has_entry(a, &rp.spec.entry)
            })
        })
}

fn resolve_panel_entry_url(asset: Option<&RegisteredAsset>, deferred_prefix: Option<&str>, entry: &str) -> String {
    if let Some(a) = asset {
        if let Some(idx) = &a.verified_index {
            return format!("{MARE_ASSETS_V1_PREFIX}{}/{entry}", idx.dist_hex);
        }
        let base = a.prefix.trim_end_matches('/');
        return format!("{base}/{entry}");
    }
    let base = deferred_prefix.unwrap_or("/").trim_end_matches('/');
    format!("{base}/{entry}")
}

fn verify_disk_entry(canonical_dir: &Path, entry: &str) -> bool {
    let Some(norm_entry) = normalize_rel_file(entry) else { return false };
    let Some(rel) = safe_relative_subpath(&norm_entry) else { return false };
    let candidate = canonical_dir.join(rel);
    let Ok(canon) = dunce::canonicalize(&candidate) else { return false };
    canon.starts_with(canonical_dir)
        && canon.is_file()
        && path_to_forward_slash_rel(&canon, canonical_dir).is_some_and(|rel_canon| rel_canon == norm_entry)
}

fn find_deferred_declarative_web(
    kernel: &Kernel,
    plugin: &str,
    panel_id: &str,
    entry: &str,
) -> Option<Result<String, ServiceCallError>> {
    let defs = kernel.plugin_defs();
    let default_prefix = format!("/plugins/{}", sanitize_prefix_segment(plugin));
    for def in &defs {
        if def.name != plugin {
            continue;
        }
        let Some(src_path) = def.source.path.as_deref() else { continue };
        let base_dir = if src_path.is_dir() {
            src_path
        } else if let Some(p) = src_path.parent() {
            p
        } else {
            continue;
        };

        let check_mount =
            |dir_str: &str, prefix_opt: Option<&str>, panels: &[PanelSpecV1]| -> Result<String, ServiceCallError> {
                if panels.iter().any(|p| p.panel_id == panel_id) {
                    let msg = format!("panel `{plugin}/{panel_id}` is already declared declaratively");
                    kernel.add_problem(format!("webserver.panel_conflict: {msg}"));
                    return Err(service_err("panel_conflict", msg));
                }
                let target = base_dir.join(dir_str);
                let canonical_dir = canonicalize_asset_dir(&target, Some(base_dir))?;
                if !verify_disk_entry(&canonical_dir, entry) {
                    return Err(service_err(
                        "invalid_asset_dir",
                        format!("panel entry `{entry}` not found in plugin `{plugin}` assets"),
                    ));
                }
                normalize_asset_prefix(prefix_opt.unwrap_or(&default_prefix))
            };

        if let Some(web) = &def.web {
            return Some(check_mount(&web.dir, web.prefix.as_deref(), &web.panels));
        }
        if let Ok(Some(manifest)) = mare_plugin_manager::manifest(base_dir)
            && let Some(web) = manifest.web
        {
            let manifest_plugin = manifest.name.as_deref().unwrap_or(plugin);
            if manifest_plugin == plugin {
                return Some(check_mount(&web.dir, web.prefix.as_deref(), &web.panels));
            }
        }
    }
    None
}

fn eval_panel_for_caller(
    panel: &PanelSpecV1,
    kernel: Option<&Kernel>,
    remote_admin: bool,
    caller: Option<u64>,
) -> (bool, Option<String>, Vec<String>) {
    let mut reasons = Vec::new();
    if panel.requires_remote_admin && !remote_admin {
        reasons.push("requires remote_admin privilege".to_string());
    }
    if !panel.requires_services.is_empty() {
        match kernel {
            Some(k) => {
                for req in &panel.requires_services {
                    if let Err(reason) = k.check_service_requirement_for_rpc_caller(
                        &req.service,
                        &req.methods,
                        &req.capabilities,
                        remote_admin,
                        caller,
                    ) {
                        reasons.push(reason);
                    }
                }
            }
            None => {
                for req in &panel.requires_services {
                    reasons.push(format!("missing active session kernel for required service '{}'", req.service));
                }
            }
        }
    }
    if !reasons.is_empty() {
        return (false, Some(reasons.join("; ")), Vec::new());
    }
    let mut authorized = BTreeSet::new();
    for req in &panel.requires_services {
        for method in &req.methods {
            authorized.insert(format!("{}.{}", req.service, method));
        }
        if let Some(k) = kernel {
            for opt_method in &req.optional_methods {
                if k.check_service_requirement_for_rpc_caller(
                    &req.service,
                    std::slice::from_ref(opt_method),
                    &[],
                    remote_admin,
                    caller,
                )
                .is_ok()
                {
                    authorized.insert(format!("{}.{}", req.service, opt_method));
                }
            }
        }
    }
    (true, None, authorized.into_iter().collect())
}

fn normalize_panel_json_arrays(val: &mut serde_json::Value) {
    let Some(obj) = val.as_object_mut() else { return };
    if let Some(reqs) = obj.get_mut("requires_services") {
        if reqs.as_object().is_some_and(|m| m.is_empty()) {
            *reqs = serde_json::Value::Array(Vec::new());
        } else if let Some(arr) = reqs.as_array_mut() {
            for item in arr.iter_mut() {
                if let Some(req_obj) = item.as_object_mut() {
                    for key in ["methods", "optional_methods", "capabilities"] {
                        if let Some(v) = req_obj.get_mut(key)
                            && v.as_object().is_some_and(|m| m.is_empty())
                        {
                            *v = serde_json::Value::Array(Vec::new());
                        }
                    }
                }
            }
        }
    }
}

/// Install `mare.webserver` primitives onto `mare` for the built-in `webserver` service plugin.
pub(crate) fn install_lua(
    lua: &Lua,
    mare: &Table,
    registry: Rc<WebRegistry>,
    kernel: Weak<KernelInner>,
    host_id: u64,
    session_id_cell: Rc<RefCell<Option<String>>>,
    cwd: PathBuf,
) -> anyhow::Result<()> {
    let tbl = lua.create_table()?;

    let reg_get = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "get", move |lua, ()| {
        let info = reg_get.listener();
        let mut val = serde_json::json!({ "running": info.running });
        if info.running {
            if let Some(u) = &info.url {
                val["url"] = u.clone().into();
            }
            if let Some(u) = &info.ws_url {
                val["ws_url"] = u.clone().into();
            }
            if let Some(h) = &info.host {
                val["host"] = h.clone().into();
            }
            if let Some(p) = info.port {
                val["port"] = p.into();
            }
            val["tls"] = info.tls.into();
            val["trusted_hosts"] = serde_json::json!(info.trusted_hosts);
        }
        mare_shared::lua::json_to_lua(lua, &val)
    })?;

    let reg_routes = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "list_routes", move |lua, ()| {
        mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(reg_routes.list_routes()))
    })?;

    let reg_assets = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "list_assets", move |lua, ()| {
        mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(reg_assets.list_assets()))
    })?;

    let reg_panels = registry.clone();
    let k_panels = kernel.clone();
    let sid_panels = session_id_cell.clone();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "list_panels",
        move |lua, (session_id, remote_admin, caller): (Option<String>, Option<bool>, Value)| {
            if let Some(requested_sid) = session_id {
                let trimmed = requested_sid.trim();
                let current_sid = sid_panels.borrow();
                if trimmed.is_empty() || current_sid.as_deref() != Some(trimmed) {
                    return Err(mlua::Error::external(ServiceCallError::Coded(ErrorValue {
                        code: "unknown_session".to_string(),
                        message: format!("unknown session `{requested_sid}`"),
                        data: None,
                    })));
                }
            }
            let k = Kernel::from_weak(&k_panels);
            let caller_id = k.as_ref().and_then(|kernel| kernel.resolve_lua_caller_id(&caller));
            let panels = reg_panels.list_panels_for_caller(k.as_ref(), remote_admin.unwrap_or(true), caller_id);
            let val = serde_json::to_value(panels)
                .map_err(|e| mlua::Error::external(format!("failed to serialize panels: {e}")))?;
            mare_shared::lua::json_to_lua(lua, &val)
        },
    )?;

    let reg_rp = registry.clone();
    let k_rp = kernel;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_panel",
        move |lua, (owner_name, params): (Option<String>, Value)| {
            let mut val = mare_shared::lua::strict_lua_to_json(lua, params).map_err(|e| {
                mlua::Error::external(service_err("invalid_panel", format!("invalid panel specification: {e}")))
            })?;
            normalize_panel_json_arrays(&mut val);
            let spec: PanelSpecV1 = serde_json::from_value(val).map_err(|e| {
                mlua::Error::external(service_err("invalid_panel", format!("invalid panel specification: {e}")))
            })?;
            let plugin = owner_name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "root".to_string());
            let k = Kernel::from_weak(&k_rp);
            let reg_id = reg_rp.register_panel(host_id, k.as_ref(), plugin, spec).map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_rp);
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_panel(&reg_id));
                Ok(removed)
            })
        },
    )?;

    let reg_r = registry.clone();
    let sid_r = session_id_cell.clone();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_route",
        move |lua, (owner_name, path, opts): (Option<String>, String, Option<Table>)| {
            let method = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("method").ok().flatten())
                .unwrap_or_else(|| "GET".to_string());
            let handle: Option<Function> = opts.as_ref().and_then(|o| o.get("handle").ok());
            let handle = handle.ok_or_else(|| {
                mlua::Error::external(service_err("invalid_route", "register_route requires a `handle` callback"))
            })?;
            let reg_key = Rc::new(RefCell::new(Some(lua.create_registry_value(handle)?)));
            let reg_key_cb = reg_key.clone();
            let weak_lua = lua.weak();
            let cb: RouteCallback = Rc::new(move |req: WebRouteRequest| {
                let weak_lua = weak_lua.clone();
                let func = weak_lua
                    .try_upgrade()
                    .and_then(|l| reg_key_cb.borrow().as_ref().and_then(|k| l.registry_value::<Function>(k).ok()));
                Box::pin(async move {
                    let Some(func) = func else {
                        return Err("route handler lua VM unavailable".to_string());
                    };
                    let Some(l) = weak_lua.try_upgrade() else {
                        return Err("route handler lua VM gone".to_string());
                    };
                    let req_json = serde_json::to_value(&req).map_err(|e| e.to_string())?;
                    let req_val = mare_shared::lua::json_to_lua(&l, &req_json).map_err(|e| e.to_string())?;
                    let res = func.call_async::<Value>(req_val).await.map_err(|e| e.to_string())?;
                    let res_json = mare_shared::lua::strict_lua_to_json(&l, res).map_err(|e| e.to_string())?;
                    serde_json::from_value::<WebRouteResponse>(res_json)
                        .map_err(|e| format!("route handler response invalid: {e}"))
                })
            });
            let route_id = reg_r
                .register_route(&method, &path, host_id, sid_r.clone(), owner_name, cb)
                .map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_r);
            let weak_lua_drop = lua.weak();
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                if let Some(key) = reg_key.borrow_mut().take()
                    && let Some(l) = weak_lua_drop.try_upgrade()
                {
                    let _ = l.remove_registry_value(key);
                }
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_route(&route_id));
                Ok(removed)
            })
        },
    )?;

    let reg_a = registry;
    let sid_a = session_id_cell;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_assets",
        move |lua, (owner_name, dir, opts): (Option<String>, String, Option<Table>)| {
            let prefix = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("prefix").ok().flatten())
                .unwrap_or_else(|| "/".to_string());
            let index = opts.as_ref().and_then(|o| o.get::<Option<String>>("index").ok().flatten());
            let fallback = opts.as_ref().and_then(|o| o.get::<Option<String>>("fallback").ok().flatten());
            let raw_path = Path::new(&dir);
            let resolved_dir = if raw_path.is_absolute() { raw_path.to_path_buf() } else { cwd.join(raw_path) };
            let asset_id = reg_a
                .register_assets_with_logical_root(
                    RegisterAssetsArgs {
                        prefix: &prefix,
                        dir: &resolved_dir,
                        root_guard: None,
                        index: index.as_deref(),
                        fallback: fallback.as_deref(),
                        host_id,
                        owner_session_id: sid_a.clone(),
                        plugin: owner_name,
                        declarative: false,
                    },
                    Some(&cwd),
                )
                .map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_a);
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_asset(&asset_id));
                Ok(removed)
            })
        },
    )?;

    mare.set(mare_plugin::WEBSERVER_GLOBAL_NAME, tbl)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_host_without_shutdown_is_pruned_from_weak_registry() {
        let registry = WebRegistry::new();
        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let weak = kernel.weak();
        let sid = Rc::new(RefCell::new(None));
        registry.sync_declarative_assets(42, sid, &kernel, &serde_json::json!({}), false);
        assert_eq!(registry.tracked_host_count(), 1);
        assert_eq!(weak.strong_count(), 1, "WebRegistry must not hold a strong Kernel Arc");

        drop(kernel);
        assert_eq!(weak.strong_count(), 0);
        let _ = registry.reconcile_global_panels();
        assert_eq!(registry.tracked_host_count(), 0, "dropped weak kernel entry must be pruned");
    }

    #[test]
    fn same_lua_source_upgrade_preserves_monotonic_authoritative_def_revision() {
        let dir = tempfile::tempdir().unwrap();
        let dist1 = dir.path().join("dist1");
        let dist2 = dir.path().join("dist2");
        std::fs::create_dir_all(&dist1).unwrap();
        std::fs::create_dir_all(&dist2).unwrap();
        std::fs::write(dist1.join("index.html"), "<html>1</html>").unwrap();
        std::fs::write(dist2.join("index.html"), "<html>2</html>").unwrap();
        let canon1 = dunce::canonicalize(&dist1).unwrap();
        let canon2 = dunce::canonicalize(&dist2).unwrap();
        let src_root = dunce::canonicalize(dir.path()).unwrap();

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(None));
        let lua_hash = Some([7u8; 32]);

        let make_reg = |host_id: u64, canon: PathBuf, rev: u64, from_lua: bool, hash: Option<[u8; 32]>| {
            PreparedMountRegistration {
                prefix: "/plugins/mono".to_string(),
                canonical_dir: canon,
                logical_dir: "dist".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id,
                owner_session_id: sid.clone(),
                plugin: Some("mono".to_string()),
                declarative: true,
                source_root: Some(src_root.clone()),
                from_lua,
                lua_source_hash: hash,
                def_revision: rev,
                verified_index: None,
                security_panel_entries: BTreeSet::new(),
                declared_panels: Vec::new(),
                panels: Vec::new(),
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            }
        };

        // Host 2 (rev 11) sets initial authoritative_def_revision = 11.
        registry.insert_registered_asset(make_reg(2, canon1, 11, true, lua_hash)).unwrap();
        let epoch_initial = registry.assets_snapshot()[0].asset_epoch.clone();

        // Earlier-booted host 1 (rev 10, identical Lua source hash) upgrades dist/ -> succeeds AND
        // keeps authoritative_def_revision monotonic at 11 (must not drop to 10).
        registry.insert_registered_asset(make_reg(1, canon2.clone(), 10, true, lua_hash)).unwrap();
        let after_upgrade = &registry.assets_snapshot()[0];
        assert_ne!(after_upgrade.asset_epoch, epoch_initial);
        assert_eq!(after_upgrade.canonical_dir, canon2);
        assert_eq!(after_upgrade.authoritative_def_revision, 11);

        // Stale different-hash declaration at rev 10 (< 11) must still be blocked!
        registry
            .insert_registered_asset(make_reg(3, dunce::canonicalize(&dist1).unwrap(), 10, true, Some([9u8; 32])))
            .unwrap();
        let after_stale = &registry.assets_snapshot()[0];
        assert_eq!(after_stale.canonical_dir, canon2);
        assert_eq!(after_stale.authoritative_def_revision, 11);
    }

    fn panel_spec(
        panel_id: &str,
        title: &str,
        slot: &str,
        entry: &str,
        order: i32,
        requires_remote_admin: bool,
        requires_services: Vec<mare_shared::web_panel::PanelServiceRequirement>,
    ) -> PanelSpecV1 {
        PanelSpecV1 {
            panel_id: panel_id.to_string(),
            title: title.to_string(),
            icon: Some("puzzle".to_string()),
            slot: slot.to_string(),
            entry: entry.to_string(),
            scope: mare_shared::web_panel::PanelScope::Session,
            requires_services,
            requires_remote_admin,
            order,
        }
    }

    #[test]
    fn runtime_register_panel_unifies_with_declarative_sorts_gates_and_detects_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let alpha_dist = dir.path().join("alpha-dist");
        let beta_dist = dir.path().join("beta-dist");
        std::fs::create_dir_all(&alpha_dist).unwrap();
        std::fs::create_dir_all(&beta_dist).unwrap();
        let decl_bytes = b"<html>decl</html>";
        let rt_bytes = b"<html>rt</html>";
        std::fs::write(alpha_dist.join("decl.html"), decl_bytes).unwrap();
        std::fs::write(beta_dist.join("rt.html"), rt_bytes).unwrap();

        let alpha_index = index_dist_dir_unmanifested(&alpha_dist).unwrap();
        let dist_digest = alpha_index.dist_digest.clone();
        let dist_hex = alpha_index.dist_hex.clone();
        let verified_index = Some(Arc::new(alpha_index));

        let registry = WebRegistry::new();
        let mut rx = registry.subscribe_changes();
        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let sid = Rc::new(RefCell::new(Some("sess-1".to_string())));

        let decl_spec = panel_spec("z_decl", "Declarative", "main", "decl.html", 20, true, vec![]);
        registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/alpha".to_string(),
                canonical_dir: dunce::canonicalize(&alpha_dist).unwrap(),
                logical_dir: "alpha-dist".to_string(),
                index: Some("decl.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("alpha".to_string()),
                declarative: true,
                source_root: Some(dunce::canonicalize(dir.path()).unwrap()),
                from_lua: false,
                lua_source_hash: None,
                def_revision: 1,
                verified_index,
                security_panel_entries: BTreeSet::from(["decl.html".to_string()]),
                declared_panels: vec![decl_spec.clone()],
                panels: vec![decl_spec],
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: Some("deadbeef".to_string()),
                locked_commit: Some("deadbeef".to_string()),
                branch: Some("main".to_string()),
                local: Some(false),
                dirty: Some(false),
                source_commit: Some("cafebabe".to_string()),
                release_tag: Some("v1.0.0".to_string()),
                provenance_status: ProvenanceStatus::ReleaseVerified,
                integrity_error: None,
            })
            .unwrap();

        registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/beta",
                dir: &beta_dist,
                root_guard: None,
                index: Some("rt.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("beta".to_string()),
                declarative: false,
            })
            .unwrap();

        let rt_spec = panel_spec(
            "a_rt",
            "Runtime",
            "sidebar",
            "rt.html",
            5,
            false,
            vec![mare_shared::web_panel::PanelServiceRequirement {
                service: "svc_a".to_string(),
                methods: vec!["ping".to_string()],
                optional_methods: vec![],
                capabilities: vec!["cap_x".to_string()],
            }],
        );
        let reg_id = registry.register_panel(1, Some(&kernel), "beta", rt_spec).unwrap();
        assert!(rx.has_changed().unwrap());
        let revs = *rx.borrow_and_update();
        assert!(revs.0 > 0 && revs.1 > 0);

        // Unified listing sorts by (order, plugin, panel_id) and evaluates readiness.
        let panels_admin = registry.list_panels(Some(&kernel), true);
        assert_eq!(panels_admin.len(), 2);
        assert_eq!(panels_admin[0].plugin, "beta");
        assert_eq!(panels_admin[0].panel_id, "a_rt");
        assert_eq!(panels_admin[0].entry_url, "/plugins/beta/rt.html");
        assert!(!panels_admin[0].ready);
        assert!(
            panels_admin[0].unavailable_reason.as_deref().unwrap_or_default().contains("svc_a"),
            "{:?}",
            panels_admin[0]
        );

        assert_eq!(panels_admin[1].plugin, "alpha");
        assert_eq!(panels_admin[1].panel_id, "z_decl");
        assert_eq!(panels_admin[1].entry_url, format!("/_mare/assets/v1/{dist_hex}/decl.html"));
        assert_eq!(panels_admin[1].dist_digest.as_deref(), Some(dist_digest.as_str()));
        assert_eq!(panels_admin[1].provenance.as_ref().unwrap().status, ProvenanceStatus::ReleaseVerified);
        assert_eq!(panels_admin[1].provenance.as_ref().unwrap().release_tag.as_deref(), Some("v1.0.0"));
        assert!(panels_admin[1].ready);

        // Non-remote-admin caller sees `requires_remote_admin = true` panel gated cleanly.
        let panels_non_admin = registry.list_panels(Some(&kernel), false);
        assert!(!panels_non_admin[1].ready);
        assert_eq!(panels_non_admin[1].unavailable_reason.as_deref(), Some("requires remote_admin privilege"));

        // Runtime panel entry gets security `is_panel_entry = true` during HTTP resolve.
        match registry.resolve_asset("GET", "/plugins/beta/rt.html") {
            AssetResolve::File { is_panel_entry, cache_control, .. } => {
                assert!(is_panel_entry, "runtime panel entry must be flagged as panel entrypoint");
                assert_eq!(cache_control, "no-store");
            }
            other => panic!("unexpected resolve result: {other:?}"),
        }

        // Conflict with declarative panel key returns webserver.panel_conflict + records kernel problem.
        let conflict_err = registry
            .register_panel(
                1,
                Some(&kernel),
                "alpha",
                panel_spec("z_decl", "Dup", "main", "decl.html", 1, false, vec![]),
            )
            .unwrap_err();
        match conflict_err {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
            other => panic!("expected panel_conflict, got {other:?}"),
        }
        assert!(kernel.problems().iter().any(|p| p.starts_with("webserver.panel_conflict:")));

        // Disposer unregister removes runtime panel and leaves declarative panel intact.
        assert!(registry.unregister_panel(&reg_id));
        let after_unreg = registry.list_panels(Some(&kernel), true);
        assert_eq!(after_unreg.len(), 1);
        assert_eq!(after_unreg[0].panel_id, "z_decl");
    }

    #[test]
    fn runtime_register_panel_enforces_bounds_and_multi_host_co_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(None));
        let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

        let shared_canon = dunce::canonicalize(&dist).unwrap();
        let make_shared_decl = |hid: u64| PreparedMountRegistration {
            prefix: "/plugins/shared".to_string(),
            canonical_dir: shared_canon.clone(),
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: hid,
            owner_session_id: sid.clone(),
            plugin: Some("shared".to_string()),
            declarative: true,
            source_root: Some(shared_canon.clone()),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: None,
        };
        registry.insert_registered_asset(make_shared_decl(1)).unwrap();
        registry.insert_registered_asset(make_shared_decl(2)).unwrap();

        // Co-ownership across host 1 and host 2 with identical spec deduplicates in list_panels.
        let spec = panel_spec("co", "Co-Owned", "sidebar", "p.html", 1, false, vec![]);
        registry.register_panel(1, Some(&k1), "shared", spec.clone()).unwrap();
        registry.register_panel(2, Some(&k2), "shared", spec.clone()).unwrap();
        assert_eq!(registry.list_panels(Some(&k1), true).len(), 1);

        // Host 3 registering same key with different title conflicts and poisons both hosts.
        let mut diff_spec = spec.clone();
        diff_spec.title = "Different".to_string();
        let conflict = registry.register_panel(3, Some(&k2), "shared", diff_spec).unwrap_err();
        match conflict {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
            other => panic!("expected panel_conflict, got {other:?}"),
        }

        // Removing host 1 keeps co-owned panel live for host 2; removing host 2 drops it.
        registry.remove_host(1);
        assert_eq!(registry.list_panels(Some(&k2), true).len(), 1);
        registry.remove_host(2);
        assert_eq!(registry.list_panels(Some(&k2), true).len(), 0);

        // Enforce MAX_PANELS_PER_PLUGIN = 64.
        let lim_dir = dir.path().join("lim");
        std::fs::create_dir_all(&lim_dir).unwrap();
        std::fs::write(lim_dir.join("p.html"), "<html>lim</html>").unwrap();
        registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/lim",
                dir: &lim_dir,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 10,
                owner_session_id: sid.clone(),
                plugin: Some("lim".to_string()),
                declarative: false,
            })
            .unwrap();
        for i in 0..MAX_PANELS_PER_PLUGIN {
            registry
                .register_panel(
                    10,
                    Some(&k1),
                    "lim",
                    panel_spec(&format!("p{i}"), "P", "sidebar", "p.html", 0, false, vec![]),
                )
                .unwrap();
        }
        let over_plugin = registry
            .register_panel(10, Some(&k1), "lim", panel_spec("p_overflow", "P", "sidebar", "p.html", 0, false, vec![]))
            .unwrap_err();
        match over_plugin {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_limit_reached"),
            other => panic!("expected panel_limit_reached, got {other:?}"),
        }

        // Enforce MAX_RUNTIME_PANELS = 256 globally across plugins.
        for b in 0..4 {
            let pname = format!("bulk-{b}");
            let bdir = dir.path().join(&pname);
            std::fs::create_dir_all(&bdir).unwrap();
            std::fs::write(bdir.join("p.html"), "<html>b</html>").unwrap();
            registry
                .register_assets(RegisterAssetsArgs {
                    prefix: &format!("/plugins/{pname}"),
                    dir: &bdir,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 10,
                    owner_session_id: sid.clone(),
                    plugin: Some(pname.clone()),
                    declarative: false,
                })
                .unwrap();
            let take = if b < 3 { 64 } else { 0 };
            for i in 0..take {
                registry
                    .register_panel(
                        10,
                        Some(&k1),
                        pname.clone(),
                        panel_spec(&format!("bp{i}"), "B", "sidebar", "p.html", 0, false, vec![]),
                    )
                    .unwrap();
            }
        }
        // Now at 64 + 3*64 = 256 runtime panels globally -> next registration fails.
        let over_global = registry
            .register_panel(
                10,
                Some(&k1),
                "bulk-3",
                panel_spec("overflow", "Overflow", "sidebar", "p.html", 0, false, vec![]),
            )
            .unwrap_err();
        match over_global {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_limit_reached"),
            other => panic!("expected global panel_limit_reached, got {other:?}"),
        }
    }

    #[test]
    fn runtime_panel_rebinds_across_sync_reload_handles_multi_mount_and_suppresses_unbacked_or_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let m1 = dir.path().join("m1");
        let m2 = dir.path().join("m2");
        std::fs::create_dir_all(&m1).unwrap();
        std::fs::create_dir_all(&m2).unwrap();
        std::fs::write(m1.join("first.html"), "<html>first</html>").unwrap();
        std::fs::write(m2.join("second.html"), "<html>second</html>").unwrap();

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(Some("sess-rebind".to_string())));
        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

        // Mount two non-declarative assets under the same plugin (`multi`); `second.html` exists ONLY in `m2`.
        let id1 = registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/multi-1",
                dir: &m1,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("multi".to_string()),
                declarative: false,
            })
            .unwrap();
        let id2 = registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/multi-2",
                dir: &m2,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("multi".to_string()),
                declarative: false,
            })
            .unwrap();

        let spec = panel_spec("second", "Second Mount Panel", "sidebar", "second.html", 1, false, vec![]);
        let _reg = registry.register_panel(1, Some(&kernel), "multi", spec).unwrap();
        let listed = registry.list_panels(Some(&kernel), true);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].entry_url, "/plugins/multi-2/second.html");

        // Unregistering `m2` leaves the runtime panel unbacked (`m1` does not contain `second.html`):
        // it must NOT stay active/ready with `entry_url = "/second.html"`.
        assert!(registry.unregister_asset(&id2));
        assert!(registry.list_panels(Some(&kernel), true).is_empty());
        assert!(registry.unregister_asset(&id1));

        // Simulate declarative mount replacement (`/reload config` / `sync_declarative_assets`):
        // Create a real plugin directory with declarative `web = { dir = "dist" }`, sync, register a
        // runtime panel, re-sync with updated files (rotating `asset_id`), then tamper integrity.
        let plug_root = dir.path().join("plug");
        let dist = plug_root.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("index.html"), "<html>idx</html>").unwrap();
        std::fs::write(dist.join("dyn.html"), "<html>dyn-v1</html>").unwrap();
        std::fs::write(
            plug_root.join("init.lua"),
            "return { name = 'plug', web = { dir = 'dist', prefix = '/plugins/plug' }, apply = function() end }\n",
        )
        .unwrap();

        // Register declarative asset directly on host 1, sync host 1, and register runtime panel.
        let make_decl = |integrity_err: Option<String>| PreparedMountRegistration {
            prefix: "/plugins/plug".to_string(),
            canonical_dir: dunce::canonicalize(&dist).unwrap(),
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: 1,
            owner_session_id: sid.clone(),
            plugin: Some("plug".to_string()),
            declarative: true,
            source_root: Some(dunce::canonicalize(&plug_root).unwrap()),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: Some(Arc::new(index_dist_dir_unmanifested(&dist).unwrap())),
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: integrity_err,
        };
        let decl_id_1 = registry.insert_registered_asset(make_decl(None)).unwrap();
        registry.synced_hosts.borrow_mut().insert(1);
        let _rt_plug = registry
            .register_panel(1, Some(&kernel), "plug", panel_spec("dyn", "Dyn", "sidebar", "dyn.html", 2, false, vec![]))
            .unwrap();
        assert_eq!(registry.list_panels(Some(&kernel), true).len(), 1);

        // Simulate reload replacing the declarative mount with a brand-new `asset_id` (`decl_id_2`).
        registry.assets.borrow_mut().retain(|a| a.asset_id != decl_id_1);
        std::fs::write(dist.join("dyn.html"), "<html>dyn-v2</html>").unwrap();
        let decl_id_2 = registry.insert_registered_asset(make_decl(None)).unwrap();
        assert_ne!(decl_id_1, decl_id_2);
        registry.reconcile_global_panels();

        // Runtime panel must rebind to `decl_id_2` cleanly and retain `is_panel_entry = true`.
        let after_reload = registry.list_panels(Some(&kernel), true);
        assert_eq!(after_reload.len(), 1);
        assert!(after_reload[0].entry_url.starts_with("/_mare/assets/v1/"));
        match registry.resolve_asset("GET", "/plugins/plug/dyn.html") {
            AssetResolve::File { is_panel_entry, bytes, .. } => {
                assert!(is_panel_entry);
                assert_eq!(&bytes[..], b"<html>dyn-v2</html>");
            }
            other => panic!("unexpected resolve result: {other:?}"),
        }

        // If the plugin's mount subsequently fails integrity, the runtime panel is suppressed (`active = false`).
        registry.assets.borrow_mut().retain(|a| a.asset_id != decl_id_2);
        let _decl_id_bad = registry.insert_registered_asset(make_decl(Some("tampered".to_string()))).unwrap();
        registry.reconcile_global_panels();
        assert!(registry.list_panels(Some(&kernel), true).is_empty());

        // Also test deferred `register_panel` before `sync_declarative_assets` when `sync_declarative_assets`
        // finds NO active declarative mount for the plugin -> `rp.active` becomes false once synced.
        let k_unsynced = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let def_dir = dir.path().join("def_plug");
        let def_dist = def_dir.join("dist");
        std::fs::create_dir_all(&def_dist).unwrap();
        std::fs::write(def_dist.join("panel.html"), "<html>deferred</html>").unwrap();
        std::fs::write(def_dir.join("init.lua"), "return { name = 'def_plug' }\n").unwrap();
        registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: "panel-deferred-test".to_string(),
            host_id: 99,
            plugin: "def_plug".to_string(),
            source_root: dunce::canonicalize(&def_dir).ok(),
            spec: panel_spec("def", "Def", "sidebar", "panel.html", 1, false, vec![]),
            asset_id: None,
            deferred_prefix: Some("/plugins/def_plug".to_string()),
            active: true,
        });
        assert!(registry.list_panels(Some(&k_unsynced), true).iter().any(|p| p.plugin == "def_plug"));
        // Once host 99 syncs with no backing mount present, deferred unbacked panel is suppressed.
        registry.sync_declarative_assets(99, Rc::new(RefCell::new(None)), &k_unsynced, &serde_json::json!({}), false);
        assert!(
            !registry.list_panels(Some(&k_unsynced), true).iter().any(|p| p.plugin == "def_plug"),
            "rejected/missing deferred mount after sync must suppress runtime panel"
        );
    }

    #[test]
    fn suppressed_runtime_panel_retains_is_panel_entry_classification() {
        let dir = tempfile::tempdir().unwrap();
        let dist_a = dir.path().join("dist-a");
        let dist_b = dir.path().join("dist-b");
        std::fs::create_dir_all(&dist_a).unwrap();
        std::fs::create_dir_all(&dist_b).unwrap();
        std::fs::write(dist_a.join("panel.html"), "<html>panel-a</html>").unwrap();
        std::fs::write(dist_b.join("index.html"), "<html>bad-b</html>").unwrap();

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(Some("sess-q".to_string())));
        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();

        let mount_a = registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/quar-a",
                dir: &dist_a,
                root_guard: None,
                index: Some("panel.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("quar".to_string()),
                declarative: false,
            })
            .unwrap();
        let _reg = registry
            .register_panel(
                1,
                Some(&kernel),
                "quar",
                panel_spec("q", "Quarantined", "sidebar", "panel.html", 1, false, vec![]),
            )
            .unwrap();
        assert_eq!(registry.list_panels(Some(&kernel), true).len(), 1);

        // Second mount for `quar` on the same host has `integrity_error` -> `reconcile_global_panels` suppresses `rp.active`.
        let bad_b = registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/quar-b".to_string(),
                canonical_dir: dunce::canonicalize(&dist_b).unwrap(),
                logical_dir: "dist".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("quar".to_string()),
                declarative: true,
                source_root: Some(dunce::canonicalize(&dist_b).unwrap()),
                from_lua: true,
                lua_source_hash: None,
                def_revision: 1,
                verified_index: None,
                security_panel_entries: BTreeSet::new(),
                declared_panels: Vec::new(),
                panels: Vec::new(),
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: Some("bad manifest".to_string()),
            })
            .unwrap();
        registry.reconcile_global_panels();
        assert!(
            registry.list_panels(Some(&kernel), true).is_empty(),
            "suppressed runtime panel must not be listed while integrity_error exists"
        );

        // Healthy mount A still serves `panel.html` and MUST retain `is_panel_entry = true`.
        match registry.resolve_asset("GET", "/plugins/quar-a/panel.html") {
            AssetResolve::File { is_panel_entry, cache_control, .. } => {
                assert!(is_panel_entry, "suppressed runtime panel must stay classified as panel entrypoint");
                assert_eq!(cache_control, "no-store");
            }
            other => panic!("unexpected resolve result: {other:?}"),
        }

        // Replace mount B with a conflicting declarative panel declaration for `(quar, q)` (`mixed_conflict`)
        // -> runtime panel remains suppressed (`rp.active == false`) AND mount A still classifies as panel entry.
        registry.unregister_asset(&bad_b);
        let conflict_spec = panel_spec("q", "Declarative Conflict", "main", "panel.html", 2, false, vec![]);
        let _decl_c = registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/quar-c".to_string(),
                canonical_dir: dunce::canonicalize(&dist_b).unwrap(),
                logical_dir: "dist".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id: 2,
                owner_session_id: sid,
                plugin: Some("quar".to_string()),
                declarative: true,
                source_root: Some(dunce::canonicalize(&dist_b).unwrap()),
                from_lua: true,
                lua_source_hash: None,
                def_revision: 1,
                verified_index: None,
                security_panel_entries: BTreeSet::new(),
                declared_panels: vec![conflict_spec.clone()],
                panels: vec![conflict_spec],
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            })
            .unwrap();
        registry.reconcile_global_panels();
        assert!(registry.list_panels(Some(&kernel), true).is_empty());
        assert!(!registry.panel_conflicts().is_empty());
        match registry.resolve_asset("GET", "/plugins/quar-a/panel.html") {
            AssetResolve::File { is_panel_entry, cache_control, .. } => {
                assert!(is_panel_entry, "mixed_conflict runtime panel must retain panel classification");
                assert_eq!(cache_control, "no-store");
            }
            other => panic!("unexpected resolve result: {other:?}"),
        }
        assert!(registry.assets_snapshot().iter().any(|a| a.asset_id == mount_a));
    }

    #[cfg(unix)]
    #[test]
    fn runtime_panel_rejects_symlink_alias_entry_mismatch() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        let panels_dir = dist.join("panels");
        std::fs::create_dir_all(&panels_dir).unwrap();
        std::fs::write(panels_dir.join("target.html"), "<html>target</html>").unwrap();
        std::fs::write(panels_dir.join("direct.html"), "<html>direct</html>").unwrap();
        symlink(panels_dir.join("target.html"), panels_dir.join("alias.html")).unwrap();

        let registry = WebRegistry::new();
        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/plugins/sym",
                dir: &dist,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: Rc::new(RefCell::new(None)),
                plugin: Some("sym".to_string()),
                declarative: false,
            })
            .unwrap();

        // Symlink whose canonical relative path differs (`panels/target.html` != `panels/alias.html`) is rejected.
        let alias_err = registry
            .register_panel(
                1,
                Some(&kernel),
                "sym",
                panel_spec("a", "Alias", "sidebar", "panels/alias.html", 1, false, vec![]),
            )
            .unwrap_err();
        match alias_err {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.invalid_asset_dir"),
            other => panic!("expected invalid_asset_dir, got {other:?}"),
        }

        // Exact canonical relative path succeeds and classifies identically during HTTP lookup.
        registry
            .register_panel(
                1,
                Some(&kernel),
                "sym",
                panel_spec("d", "Direct", "sidebar", "panels/direct.html", 1, false, vec![]),
            )
            .unwrap();
        match registry.resolve_asset("GET", "/plugins/sym/panels/direct.html") {
            AssetResolve::File { is_panel_entry, .. } => assert!(is_panel_entry),
            other => panic!("unexpected resolve result: {other:?}"),
        }
    }

    #[test]
    fn runtime_panel_isolates_distinct_sources_and_rebinds_when_reload_drops_entry() {
        let dir = tempfile::tempdir().unwrap();
        let src_a = dir.path().join("src-a");
        let dist_a = src_a.join("dist");
        let src_b = dir.path().join("src-b");
        let dist_b = src_b.join("dist");
        std::fs::create_dir_all(&dist_a).unwrap();
        std::fs::create_dir_all(&dist_b).unwrap();
        std::fs::write(dist_a.join("only_a.html"), "<html>a</html>").unwrap();
        std::fs::write(dist_b.join("only_b.html"), "<html>b</html>").unwrap();
        std::fs::write(src_a.join("init.lua"), "return { name = 'shared_name', web = { dir = 'dist' } }\n").unwrap();
        std::fs::write(src_b.join("init.lua"), "return { name = 'shared_name', web = { dir = 'dist' } }\n").unwrap();

        let registry = WebRegistry::new();
        let sid_1 = Rc::new(RefCell::new(Some("s1".to_string())));
        let sid_2 = Rc::new(RefCell::new(Some("s2".to_string())));

        let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let def1 = k1
            .load_def(&mare_kernel::PluginSource {
                name_hint: "shared_name".into(),
                origin: mare_kernel::Origin::User,
                path: Some(src_a.join("init.lua")),
                code: None,
            })
            .unwrap();
        assert!(k1.merge_defs(vec![def1]).1.is_empty());

        let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let def2 = k2
            .load_def(&mare_kernel::PluginSource {
                name_hint: "shared_name".into(),
                origin: mare_kernel::Origin::User,
                path: Some(src_b.join("init.lua")),
                code: None,
            })
            .unwrap();
        assert!(k2.merge_defs(vec![def2]).1.is_empty());

        let canon_a = dunce::canonicalize(&src_a).unwrap();
        let canon_dist_a = dunce::canonicalize(&dist_a).unwrap();
        registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/shared-a".to_string(),
                canonical_dir: canon_dist_a,
                logical_dir: "dist".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid_1,
                plugin: Some("shared_name".to_string()),
                declarative: true,
                source_root: Some(canon_a),
                from_lua: true,
                lua_source_hash: None,
                def_revision: 1,
                verified_index: None,
                security_panel_entries: BTreeSet::new(),
                declared_panels: Vec::new(),
                panels: Vec::new(),
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            })
            .unwrap();

        // Host 2 has a DIFFERENT `source_root` (`src_b`) and must NOT cross-bind to Host 1's `src_a` mount.
        let cross_err = registry
            .register_panel(
                2,
                Some(&k2),
                "shared_name",
                panel_spec("p2", "Cross", "sidebar", "only_a.html", 1, false, vec![]),
            )
            .unwrap_err();
        match cross_err {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.invalid_asset_dir"),
            other => panic!("expected invalid_asset_dir for different source, got {other:?}"),
        }

        // Host 1 registers against its own `src_a` mount (`only_a.html`).
        registry
            .register_panel(
                1,
                Some(&k1),
                "shared_name",
                panel_spec("p1", "Own A", "sidebar", "only_a.html", 1, false, vec![]),
            )
            .unwrap();
        assert_eq!(registry.list_panels(Some(&k1), true).len(), 1);

        // Reload updates `mount`'s directory so `only_a.html` is no longer present -> `rp.asset_id` clears
        // and `rp.active` flips to false cleanly.
        let dist_a2 = src_a.join("dist2");
        std::fs::create_dir_all(&dist_a2).unwrap();
        std::fs::write(dist_a2.join("other.html"), "<html>other</html>").unwrap();
        {
            let mut assets = registry.assets.borrow_mut();
            assets[0].canonical_dir = dunce::canonicalize(&dist_a2).unwrap();
            assets[0].asset_epoch = registry.alloc_id("epoch");
        }
        registry.reconcile_global_panels();
        assert!(registry.list_panels(Some(&k1), true).is_empty());
        assert!(registry.runtime_panels.borrow().iter().all(|rp| rp.asset_id.is_none() && !rp.active));
        let _ = sid_2;
    }

    #[test]
    fn same_source_conflicts_poison_runtime_and_declarative_panels() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("conflict-plug");
        let dist = pkg.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("a.html"), "<html>a</html>").unwrap();
        std::fs::write(dist.join("b.html"), "<html>b</html>").unwrap();
        std::fs::write(
            pkg.join("init.lua"),
            r#"return {
                name = 'conflict-plug',
                web = {
                    dir = 'dist',
                    panels = {
                        { panel_id = 'dup', title = 'From Lua', slot = 'sidebar', entry = 'a.html' },
                    },
                },
                apply = function() end,
            }"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("mare-plugin.toml"),
            r#"
name = "conflict-plug"
[web]
dir = "dist"
[[web.panels]]
panel_id = "dup"
title = "From TOML"
slot = "main"
entry = "b.html"
"#,
        )
        .unwrap();

        let kernel = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let def = kernel
            .load_def(&mare_kernel::PluginSource {
                name_hint: "conflict-plug".into(),
                origin: mare_kernel::Origin::User,
                path: Some(pkg.join("init.lua")),
                code: None,
            })
            .unwrap();
        assert!(kernel.merge_defs(vec![def]).1.is_empty());
        // Make plugin active in tree (use fake tree? Actually sync checks `kernel.plugin_tree()`).
        // Let's populate via `same_source_conflicts` directly OR boot minimal tree; even cleaner:
        // verify both `sync_declarative_assets` after injecting same_source_conflicts and direct
        // `same_source_conflicts` poisoning!
        let registry = WebRegistry::new();
        registry.same_source_conflicts.borrow_mut().insert(
            1,
            vec![PanelConflictDiagnostic {
                code: "webserver.panel_conflict".to_string(),
                plugin: "conflict-plug".to_string(),
                panel_id: "dup".to_string(),
                message: "same-source conflict".to_string(),
            }],
        );
        let rt_err = registry
            .register_panel(
                1,
                Some(&kernel),
                "conflict-plug",
                panel_spec("dup", "Runtime", "sidebar", "a.html", 1, false, vec![]),
            )
            .unwrap_err();
        match rt_err {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
            other => panic!("expected panel_conflict on poisoned key, got {other:?}"),
        }

        // Pre-existing runtime panel for a poisoned same-source key is also suppressed by reconcile.
        registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: "rt-dup".to_string(),
            host_id: 1,
            plugin: "conflict-plug".to_string(),
            source_root: dunce::canonicalize(&pkg).ok(),
            spec: panel_spec("dup", "Runtime", "sidebar", "a.html", 1, false, vec![]),
            asset_id: None,
            deferred_prefix: Some("/plugins/conflict-plug".to_string()),
            active: true,
        });
        registry.reconcile_global_panels();
        assert!(registry.list_panels(Some(&kernel), true).is_empty());
    }

    #[tokio::test]
    async fn list_panels_gates_lua_only_and_admin_service_requirements() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let dist = dir.path().join("dist");
                std::fs::create_dir_all(&dist).unwrap();
                std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

                let plugins_dir = dir.path().join(".mare").join("plugins").join("gated_prov");
                std::fs::create_dir_all(&plugins_dir).unwrap();
                std::fs::write(
                    plugins_dir.join("init.lua"),
                    r#"
                    return {
                        name = "gated_prov",
                        provide = { "gated_svc" },
                        contracts = {
                            gated_svc = {
                                methods = {
                                    lua_only = {
                                        doc = "lua only",
                                        expose = "lua",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    admin_op = {
                                        doc = "admin rpc",
                                        expose = "both",
                                        admin = true,
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        },
                        apply = function(ctx)
                            local lib = require("mare_lib")
                            lib.service(ctx, "gated_svc", {
                                lua_only = function() return true end,
                                admin_op = function() return true end,
                            })
                        end,
                    }
                    "#,
                )
                .unwrap();

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({ "plugins": { "session": { "enabled": false } } }),
                    load_init: false,
                    project_trusted: true,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                let kernel = &host.kernel;

                let registry = WebRegistry::new();
                registry
                    .register_assets(RegisterAssetsArgs {
                        prefix: "/plugins/gated",
                        dir: &dist,
                        root_guard: None,
                        index: None,
                        fallback: None,
                        host_id: 1,
                        owner_session_id: Rc::new(RefCell::new(None)),
                        plugin: Some("gated".to_string()),
                        declarative: false,
                    })
                    .unwrap();
                registry
                    .register_panel(
                        1,
                        Some(kernel),
                        "gated",
                        panel_spec(
                            "lua_req",
                            "Lua Req",
                            "sidebar",
                            "p.html",
                            1,
                            false,
                            vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "gated_svc".into(),
                                methods: vec!["lua_only".into()],
                                optional_methods: vec![],
                                capabilities: vec![],
                            }],
                        ),
                    )
                    .unwrap();
                registry
                    .register_panel(
                        1,
                        Some(kernel),
                        "gated",
                        panel_spec(
                            "admin_req",
                            "Admin Req",
                            "sidebar",
                            "p.html",
                            2,
                            false,
                            vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "gated_svc".into(),
                                methods: vec!["admin_op".into()],
                                optional_methods: vec![],
                                capabilities: vec![],
                            }],
                        ),
                    )
                    .unwrap();

                let non_admin = registry.list_panels(Some(kernel), false);
                assert!(
                    non_admin[0].unavailable_reason.as_deref().unwrap_or_default().contains("not exported to RPC"),
                    "non_admin={non_admin:?}, problems={:?}",
                    kernel.problems()
                );
                assert!(!non_admin[0].ready);
                assert!(!non_admin[1].ready);
                assert!(
                    non_admin[1].unavailable_reason.as_deref().unwrap_or_default().contains("requires remote_admin"),
                    "non_admin={non_admin:?}, problems={:?}",
                    kernel.problems()
                );

                let admin = registry.list_panels(Some(kernel), true);
                assert!(!admin[0].ready);
                assert!(admin[1].ready);
            })
            .await;
    }

    #[test]
    fn change_revisions_persist_without_subscribers_and_multi_asset_diff_clears_ambiguous_fields() {
        let dir = tempfile::tempdir().unwrap();
        let d1 = dir.path().join("d1");
        let d2 = dir.path().join("d2");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::write(d1.join("index.html"), "<h1>1</h1>").unwrap();
        std::fs::write(d2.join("index.html"), "<h1>2</h1>").unwrap();

        let registry = WebRegistry::new();
        assert_eq!(registry.current_revisions(), (0, 0));

        // Zero active `subscribe_changes()` receivers: `send_replace` persists revisions & single-asset metadata.
        registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/p1",
                dir: &d1,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 1,
                owner_session_id: Rc::new(RefCell::new(None)),
                plugin: Some("p1".into()),
                declarative: false,
            })
            .unwrap();
        assert_eq!(registry.current_revisions(), (1, 0));
        let c1 = registry.last_assets_change().unwrap();
        assert_eq!(c1.revision, 1);
        assert_eq!(c1.plugin.as_deref(), Some("p1"));
        assert_eq!(c1.prefix.as_deref(), Some("/p1"));

        // Registering a second asset ONLY reports the newly added `p2` metadata (diffing before vs after).
        registry
            .register_assets(RegisterAssetsArgs {
                prefix: "/p2",
                dir: &d2,
                root_guard: None,
                index: None,
                fallback: None,
                host_id: 2,
                owner_session_id: Rc::new(RefCell::new(None)),
                plugin: Some("p2".into()),
                declarative: false,
            })
            .unwrap();
        let c2 = registry.last_assets_change().unwrap();
        assert_eq!(c2.revision, 2);
        assert_eq!(c2.plugin.as_deref(), Some("p2"));
        assert_eq!(c2.prefix.as_deref(), Some("/p2"));

        // Multi-asset change in one notification (`before` had 2 mounts, `after` has 0 via remove_host on same host):
        // move both to host 1 and call `remove_host(1)` -> both removed in one batch -> ambiguous metadata is `None`.
        {
            let mut assets = registry.assets.borrow_mut();
            for a in assets.iter_mut() {
                a.owners = BTreeSet::from([9]);
            }
        }
        registry.remove_host(9);
        assert_eq!(registry.current_revisions(), (3, 0));
        let c3 = registry.last_assets_change().unwrap();
        assert_eq!(c3.revision, 3);
        assert_eq!(c3.plugin, None);
        assert_eq!(c3.prefix, None);
        assert_eq!(c3.asset_epoch, None);
    }

    #[test]
    fn distinct_sources_with_identical_plugin_panel_spec_conflict_and_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let src_a = dir.path().join("src-a");
        let dist_a = src_a.join("dist");
        let src_b = dir.path().join("src-b");
        let dist_b = src_b.join("dist");
        std::fs::create_dir_all(&dist_a).unwrap();
        std::fs::create_dir_all(&dist_b).unwrap();
        std::fs::write(dist_a.join("p.html"), "<html>a</html>").unwrap();
        std::fs::write(dist_b.join("p.html"), "<html>b</html>").unwrap();
        std::fs::write(src_a.join("init.lua"), "return { name = 'same_name', web = { dir = 'dist' } }\n").unwrap();
        std::fs::write(src_b.join("init.lua"), "return { name = 'same_name', web = { dir = 'dist' } }\n").unwrap();

        let k1 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let d1 = k1
            .load_def(&mare_kernel::PluginSource {
                name_hint: "same_name".into(),
                origin: mare_kernel::Origin::User,
                path: Some(src_a.join("init.lua")),
                code: None,
            })
            .unwrap();
        assert!(k1.merge_defs(vec![d1]).1.is_empty());

        let k2 = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let d2 = k2
            .load_def(&mare_kernel::PluginSource {
                name_hint: "same_name".into(),
                origin: mare_kernel::Origin::User,
                path: Some(src_b.join("init.lua")),
                code: None,
            })
            .unwrap();
        assert!(k2.merge_defs(vec![d2]).1.is_empty());

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(None));
        let canon_a = dunce::canonicalize(&src_a).unwrap();
        let canon_b = dunce::canonicalize(&src_b).unwrap();
        let make_decl = |hid: u64, prefix: &str, dist: &Path, src: PathBuf| PreparedMountRegistration {
            prefix: prefix.to_string(),
            canonical_dir: dunce::canonicalize(dist).unwrap(),
            logical_dir: "dist".to_string(),
            index: Some("index.html"),
            fallback: None,
            host_id: hid,
            owner_session_id: sid.clone(),
            plugin: Some("same_name".to_string()),
            declarative: true,
            source_root: Some(src),
            from_lua: true,
            lua_source_hash: None,
            def_revision: 1,
            verified_index: None,
            security_panel_entries: BTreeSet::new(),
            declared_panels: Vec::new(),
            panels: Vec::new(),
            content_hash: None,
            content_hash_status: ContentHashStatus::Absent,
            commit: None,
            locked_commit: None,
            branch: None,
            local: Some(true),
            dirty: None,
            source_commit: None,
            release_tag: None,
            provenance_status: ProvenanceStatus::LocalDev,
            integrity_error: None,
        };
        let asset_a =
            registry.insert_registered_asset(make_decl(1, "/plugins/same-a", &dist_a, canon_a.clone())).unwrap();
        let asset_b =
            registry.insert_registered_asset(make_decl(2, "/plugins/same-b", &dist_b, canon_b.clone())).unwrap();

        let identical_spec = panel_spec("main", "Same", "sidebar", "p.html", 1, false, vec![]);
        registry.register_panel(1, Some(&k1), "same_name", identical_spec.clone()).unwrap();

        // Different source_root with identical `(plugin, panel_id, PanelSpecV1)` must conflict, never dedup.
        let err = registry.register_panel(2, Some(&k2), "same_name", identical_spec.clone()).unwrap_err();
        match err {
            ServiceCallError::Coded(ev) => assert_eq!(ev.code, "webserver.panel_conflict"),
            other => panic!("expected panel_conflict, got {other:?}"),
        }

        // Direct reconciliation when two different-source runtime panels share `(plugin, panel_id)`
        // quarantines both rather than picking a winner.
        registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: "panel-other-src".to_string(),
            host_id: 2,
            plugin: "same_name".to_string(),
            source_root: Some(canon_b),
            spec: identical_spec,
            asset_id: Some(asset_b),
            deferred_prefix: None,
            active: true,
        });
        let conflicts = registry.reconcile_global_panels();
        assert!(!conflicts.is_empty());
        assert!(registry.list_panels(Some(&k1), true).is_empty());
        assert!(registry.list_panels(Some(&k2), true).is_empty());
        let _ = (asset_a, canon_a);
    }

    #[tokio::test]
    async fn list_panels_for_caller_allows_internal_capabilities_and_gates_peer_methods() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let dist = dir.path().join("dist");
                std::fs::create_dir_all(&dist).unwrap();
                std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();

                let plugins_dir = dir.path().join(".mare").join("plugins").join("cap_prov");
                std::fs::create_dir_all(&plugins_dir).unwrap();
                std::fs::write(
                    plugins_dir.join("init.lua"),
                    r#"
                    return {
                        name = "cap_prov",
                        provide = { "cap_svc" },
                        contracts = {
                            cap_svc = {
                                capabilities = {
                                    lua_cap = { doc = "internal lua capability", method = "lua_only" },
                                },
                                methods = {
                                    lua_only = {
                                        doc = "internal capability backing method",
                                        expose = "lua",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    public_cap_op = {
                                        doc = "rpc method backed by internal lua capability",
                                        expose = "both",
                                        access = "peer_default",
                                        requires_capabilities = { "lua_cap" },
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                    primary_op = {
                                        doc = "primary only rpc method",
                                        expose = "both",
                                        access = "primary",
                                        params = { type = "object", properties = {}, additionalProperties = false },
                                        order = {},
                                        result = { type = "boolean" },
                                    },
                                },
                            },
                        },
                        apply = function(ctx)
                            local lib = require("mare_lib")
                            lib.service(ctx, "cap_svc", {
                                lua_only = function() return true end,
                                public_cap_op = function() return true end,
                                primary_op = function() return true end,
                            })
                        end,
                    }
                    "#,
                )
                .unwrap();

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({ "plugins": { "session": { "enabled": false } } }),
                    load_init: false,
                    project_trusted: true,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                let kernel = &host.kernel;

                let registry = WebRegistry::new();
                registry
                    .register_assets(RegisterAssetsArgs {
                        prefix: "/plugins/cap",
                        dir: &dist,
                        root_guard: None,
                        index: None,
                        fallback: None,
                        host_id: 1,
                        owner_session_id: Rc::new(RefCell::new(None)),
                        plugin: Some("cap".to_string()),
                        declarative: false,
                    })
                    .unwrap();
                registry
                    .register_panel(
                        1,
                        Some(kernel),
                        "cap",
                        panel_spec(
                            "cap_ok",
                            "Cap OK",
                            "sidebar",
                            "p.html",
                            1,
                            false,
                            vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "cap_svc".into(),
                                methods: vec!["public_cap_op".into()],
                                optional_methods: vec![],
                                capabilities: vec!["lua_cap".into()],
                            }],
                        ),
                    )
                    .unwrap();
                registry
                    .register_panel(
                        1,
                        Some(kernel),
                        "cap",
                        panel_spec(
                            "primary_req",
                            "Primary Req",
                            "sidebar",
                            "p.html",
                            2,
                            false,
                            vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "cap_svc".into(),
                                methods: vec!["primary_op".into()],
                                optional_methods: vec![],
                                capabilities: vec![],
                            }],
                        ),
                    )
                    .unwrap();

                // Owner sees both panels ready despite `lua_cap` being backed by an `expose = "lua"` method.
                let owner_panels = registry.list_panels_for_caller(Some(kernel), false, None);
                assert!(owner_panels[0].ready, "{owner_panels:?}");
                assert!(owner_panels[1].ready, "{owner_panels:?}");

                // Peer caller sees `public_cap_op` ready (`peer_default`), while `primary_op` is denied.
                let peer_ctx = kernel.open_owner("peer-panel-caller", "user").unwrap();
                kernel.set_caller_access(
                    peer_ctx,
                    Some(mare_kernel::CallerAccess {
                        is_peer: true,
                        allows: Rc::new(|_, _, access| access == "peer_default"),
                        allows_session_path: Rc::new(|| false),
                    }),
                );
                let peer_panels = registry.list_panels_for_caller(Some(kernel), false, Some(peer_ctx));
                assert!(peer_panels[0].ready, "{peer_panels:?}");
                assert!(!peer_panels[1].ready, "{peer_panels:?}");
                assert!(
                    peer_panels[1].unavailable_reason.as_deref().unwrap_or_default().contains("peer caller"),
                    "{peer_panels:?}"
                );
            })
            .await;
    }

    #[test]
    fn panel_change_notification_does_not_inherit_unrelated_asset_epoch_on_none_or_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let d_unrel = dir.path().join("unrel");
        let d_decl = dir.path().join("decl");
        let d_def = dir.path().join("def_plug");
        let d_def_dist = d_def.join("dist");
        std::fs::create_dir_all(&d_unrel).unwrap();
        std::fs::create_dir_all(&d_decl).unwrap();
        std::fs::create_dir_all(&d_def_dist).unwrap();
        std::fs::write(d_unrel.join("index.html"), "<html>u</html>").unwrap();
        std::fs::write(d_decl.join("d.html"), "<html>d</html>").unwrap();
        std::fs::write(d_def_dist.join("p.html"), "<html>p</html>").unwrap();

        let registry = WebRegistry::new();
        let sid = Rc::new(RefCell::new(None));

        // 1. Panel change whose `asset_epoch` is `None` (deferred panel) in the SAME notification as an
        //    unrelated single asset change must NOT inherit the unrelated asset's `asset_epoch`.
        let before_assets = registry.assets_signature();
        let before_panels = registry.panels_signature();
        registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/unrel".to_string(),
                canonical_dir: dunce::canonicalize(&d_unrel).unwrap(),
                logical_dir: "unrel".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid.clone(),
                plugin: Some("unrel".to_string()),
                declarative: false,
                source_root: None,
                from_lua: false,
                lua_source_hash: None,
                def_revision: 0,
                verified_index: None,
                security_panel_entries: BTreeSet::new(),
                declared_panels: Vec::new(),
                panels: Vec::new(),
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            })
            .unwrap();
        registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: "panel-def-none".to_string(),
            host_id: 1,
            plugin: "def_none".to_string(),
            source_root: dunce::canonicalize(&d_def).ok(),
            spec: panel_spec("n1", "None Epoch", "sidebar", "p.html", 1, false, vec![]),
            asset_id: None,
            deferred_prefix: Some("/plugins/def_none".to_string()),
            active: true,
        });
        registry.reconcile_global_panels();
        registry.notify_changes_if_needed(&before_assets, &before_panels, "mixed_batch");
        assert_eq!(registry.last_panels_change().unwrap().asset_epoch, None);
        assert!(registry.last_assets_change().unwrap().asset_epoch.is_some());

        // 2. Batch changing BOTH a panel with `Some(epoch)` and a panel with `None` must emit `asset_epoch: None`.
        let before_assets_2 = registry.assets_signature();
        let before_panels_2 = registry.panels_signature();
        let decl_spec = panel_spec("d1", "Decl Epoch", "main", "d.html", 2, false, vec![]);
        registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/plugins/decl_p".to_string(),
                canonical_dir: dunce::canonicalize(&d_decl).unwrap(),
                logical_dir: "decl".to_string(),
                index: Some("index.html"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid,
                plugin: Some("decl_p".to_string()),
                declarative: true,
                source_root: Some(dunce::canonicalize(&d_decl).unwrap()),
                from_lua: true,
                lua_source_hash: None,
                def_revision: 1,
                verified_index: None,
                security_panel_entries: BTreeSet::from(["d.html".to_string()]),
                declared_panels: vec![decl_spec.clone()],
                panels: vec![decl_spec],
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            })
            .unwrap();
        registry.runtime_panels.borrow_mut().push(RegisteredRuntimePanel {
            registration_id: "panel-def-none-2".to_string(),
            host_id: 1,
            plugin: "def_none".to_string(),
            source_root: dunce::canonicalize(&d_def).ok(),
            spec: panel_spec("n2", "None Epoch 2", "sidebar", "p.html", 3, false, vec![]),
            asset_id: None,
            deferred_prefix: Some("/plugins/def_none".to_string()),
            active: true,
        });
        registry.reconcile_global_panels();
        registry.notify_changes_if_needed(&before_assets_2, &before_panels_2, "mixed_some_and_none");
        assert_eq!(registry.last_panels_change().unwrap().asset_epoch, None);
    }

    #[test]
    fn verified_snapshot_reuses_shared_bytes_without_copy_and_skips_bytes_on_head_and_304() {
        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        let js_payload = format!("export const data = '{}';\n", "z".repeat(1024));
        std::fs::write(dist.join("app.js"), js_payload.as_bytes()).unwrap();
        let raw_sha: [u8; 32] = Sha256::digest(js_payload.as_bytes()).into();
        let dist_digest = crate::web_assets::compute_dist_digest([("app.js", js_payload.len() as u64, &raw_sha)]);
        std::fs::write(
            dir.path().join("web-build.json"),
            serde_json::json!({
                "schema_version": 1,
                "plugin": "zero-copy",
                "dist_digest": dist_digest,
                "files": [{
                    "path": "app.js",
                    "size": js_payload.len(),
                    "sha256": format!("sha256:{}", hex::encode(raw_sha)),
                }]
            })
            .to_string(),
        )
        .unwrap();
        let canonical_dist = dunce::canonicalize(&dist).unwrap();
        let (_manifest, verified_index) = crate::web_assets::verify_build_manifest_and_index(
            dir.path(),
            &canonical_dist,
            "web-build.json",
            "zero-copy",
        )
        .unwrap();
        let expected_ptr = verified_index.files["app.js"].bytes.as_ptr();
        let expected_etag = verified_index.files["app.js"].etag.clone();

        let registry = WebRegistry::default();
        let sid = Rc::new(RefCell::new(Some("s-zc".to_string())));
        registry
            .insert_registered_asset(PreparedMountRegistration {
                prefix: "/ui".to_string(),
                canonical_dir: canonical_dist,
                logical_dir: "dist".to_string(),
                index: Some("app.js"),
                fallback: None,
                host_id: 1,
                owner_session_id: sid,
                plugin: Some("zero-copy".to_string()),
                declarative: true,
                source_root: Some(dunce::canonicalize(dir.path()).unwrap()),
                from_lua: false,
                lua_source_hash: None,
                def_revision: 1,
                verified_index: Some(Arc::new(verified_index)),
                security_panel_entries: BTreeSet::new(),
                declared_panels: vec![],
                panels: vec![],
                content_hash: None,
                content_hash_status: ContentHashStatus::Absent,
                commit: None,
                locked_commit: None,
                branch: None,
                local: Some(true),
                dirty: None,
                source_commit: None,
                release_tag: None,
                provenance_status: ProvenanceStatus::LocalDev,
                integrity_error: None,
            })
            .unwrap();

        // Uncompressed GET shares the exact same buffer pointer (zero copy).
        let prep_get = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
        match resolve_prepared_asset_with(prep_get, false, |_| false, false) {
            AssetResolve::File { bytes, content_encoding, .. } => {
                assert_eq!(
                    bytes.as_ptr(),
                    expected_ptr,
                    "verified snapshot GET must share Bytes buffer without copying"
                );
                assert!(content_encoding.is_none());
            }
            other => panic!("unexpected resolve: {other:?}"),
        }

        // Conditional GET (304) and HEAD return empty Bytes without touching or copying the snapshot buffer,
        // and keep cold `gzip_cache` unpopulated (`gzip_cached() == None`).
        let prep_304 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
        assert_eq!(prep_304.gzip_cached(), None);
        match resolve_prepared_asset_with(prep_304, true, |etag| etag == expected_etag, true) {
            AssetResolve::File { bytes, content_encoding, etag, .. } => {
                assert_eq!(etag, expected_etag);
                assert!(bytes.is_empty(), "304 must not copy or carry asset bytes");
                assert!(content_encoding.is_none(), "304 must not compress");
            }
            other => panic!("unexpected resolve: {other:?}"),
        }

        let prep_head = registry.prepare_asset_lookup("HEAD", "/ui/app.js").unwrap();
        assert_eq!(prep_head.gzip_cached(), None);
        match resolve_prepared_asset_with(prep_head, false, |_| false, true) {
            AssetResolve::File { bytes, content_encoding, head_only, .. } => {
                assert!(head_only);
                assert!(bytes.is_empty(), "HEAD must not copy asset bytes");
                assert!(content_encoding.is_none(), "HEAD must not compress");
            }
            other => panic!("unexpected resolve: {other:?}"),
        }

        // Gzip GET compresses once and caches shared compressed Bytes pointer across requests (`gzip_cached() == Some(true)`).
        let prep_gz1 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
        let gz_ptr1 = match resolve_prepared_asset_with(prep_gz1, false, |_| false, true) {
            AssetResolve::File { bytes, content_encoding, .. } => {
                assert_eq!(content_encoding, Some("gzip"));
                assert!(bytes.len() < js_payload.len());
                bytes.as_ptr()
            }
            other => panic!("unexpected resolve: {other:?}"),
        };
        let prep_gz2 = registry.prepare_asset_lookup("GET", "/ui/app.js").unwrap();
        assert_eq!(prep_gz2.gzip_cached(), Some(true));
        match resolve_prepared_asset_with(prep_gz2, false, |_| false, true) {
            AssetResolve::File { bytes, content_encoding, .. } => {
                assert_eq!(content_encoding, Some("gzip"));
                assert_eq!(
                    bytes.as_ptr(),
                    gz_ptr1,
                    "subsequent gzip GET must reuse cached Bytes without recompression"
                );
            }
            other => panic!("unexpected resolve: {other:?}"),
        }
    }

    #[test]
    fn list_assets_exposes_logical_relative_dir_without_leaking_physical_paths() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let in_ws = workspace.join("web/dist");
        let outside = root.path().join("secret-home/ext-assets");
        std::fs::create_dir_all(&in_ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(in_ws.join("index.html"), "<html>in</html>").unwrap();
        std::fs::write(outside.join("index.html"), "<html>out</html>").unwrap();

        let registry = WebRegistry::new();
        registry
            .register_assets_with_logical_root(
                RegisterAssetsArgs {
                    prefix: "/in-ws",
                    dir: &in_ws,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 1,
                    owner_session_id: Rc::new(RefCell::new(None)),
                    plugin: Some("p-in".into()),
                    declarative: false,
                },
                Some(&workspace),
            )
            .unwrap();
        registry
            .register_assets_with_logical_root(
                RegisterAssetsArgs {
                    prefix: "/outside",
                    dir: &outside,
                    root_guard: None,
                    index: None,
                    fallback: None,
                    host_id: 1,
                    owner_session_id: Rc::new(RefCell::new(None)),
                    plugin: Some("p-out".into()),
                    declarative: false,
                },
                Some(&workspace),
            )
            .unwrap();

        let listed = registry.list_assets();
        let in_row = listed.iter().find(|a| a["prefix"] == "/in-ws").unwrap();
        let out_row = listed.iter().find(|a| a["prefix"] == "/outside").unwrap();
        assert_eq!(in_row["dir"], "web/dist", "inside-workspace path must be relative: {in_row}");
        assert_eq!(out_row["dir"], "ext-assets", "outside absolute path must expose basename only: {out_row}");
        let raw_root = root.path().display().to_string();
        assert!(!listed.iter().any(|a| a["dir"].as_str().unwrap_or_default().contains(&raw_root)));
    }

    #[tokio::test]
    async fn optional_methods_expose_authorized_subset_per_caller() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let dist = dir.path().join("opt-dist");
                let plugin_dir = dir.path().join(".mare/plugins/opt-plug");
                std::fs::create_dir_all(&dist).unwrap();
                std::fs::create_dir_all(&plugin_dir).unwrap();
                std::fs::write(dist.join("p.html"), "<html>panel</html>").unwrap();
                std::fs::write(
                    plugin_dir.join("init.lua"),
                    r#"
return {
    name = "opt-plug",
    provide = { "ops" },
    contracts = {
        ops = {
            methods = {
                snapshot = { doc = "read", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                inspect = { doc = "inspect", expose = "both", access = "peer", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                control = { doc = "write", expose = "both", access = "primary", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
                internal = { doc = "lua", expose = "lua", params = { type = "object", properties = {}, additionalProperties = false }, order = {}, result = { type = "object" } },
            },
        },
    },
    apply = function(ctx)
        require("mare_lib").service(ctx, "ops", {
            snapshot = function() return {} end,
            inspect = function() return {} end,
            control = function() return {} end,
            internal = function() return {} end,
        })
    end,
}
"#,
                )
                .unwrap();

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.path().to_owned(),
                    mode: mare_plugin::Mode::Rpc,
                    config: serde_json::json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                    load_init: false,
                    project_trusted: true,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                let kernel = &host.kernel;
                assert!(kernel.problems().is_empty(), "kernel problems: {:?}", kernel.problems());
                assert!(kernel.service("ops").is_some(), "ops service not live; problems: {:?}", kernel.problems());

                let registry = WebRegistry::new();
                registry
                    .register_assets(RegisterAssetsArgs {
                        prefix: "/plugins/opt",
                        dir: &dist,
                        root_guard: None,
                        index: None,
                        fallback: None,
                        host_id: 1,
                        owner_session_id: Rc::new(RefCell::new(None)),
                        plugin: Some("opt".into()),
                        declarative: false,
                    })
                    .unwrap();
                registry
                    .register_panel(
                        1,
                        Some(kernel),
                        "opt",
                        panel_spec(
                            "ops_panel",
                            "Ops Panel",
                            "sidebar",
                            "p.html",
                            1,
                            false,
                            vec![mare_shared::web_panel::PanelServiceRequirement {
                                service: "ops".into(),
                                methods: vec!["snapshot".into()],
                                optional_methods: vec![
                                    "inspect".into(),
                                    "control".into(),
                                    "internal".into(),
                                    "unimplemented".into(),
                                ],
                                capabilities: vec![],
                            }],
                        ),
                    )
                    .unwrap();

                // Owner retains mandatory + all remote-exported implemented optional methods.
                let owner_panels = registry.list_panels_for_caller(Some(kernel), true, None);
                assert!(owner_panels[0].ready, "{owner_panels:?}");
                assert_eq!(
                    owner_panels[0].methods,
                    vec!["ops.control", "ops.inspect", "ops.snapshot"],
                    "{owner_panels:?}"
                );

                // Peer granted only mandatory `ops.snapshot` -> ready=true, methods=["ops.snapshot"].
                let p_ro = kernel.open_owner("peer-ro", "user").unwrap();
                kernel.set_caller_access(
                    p_ro,
                    Some(mare_kernel::CallerAccess {
                        is_peer: true,
                        allows: Rc::new(|svc, m, _| svc == "ops" && m == "snapshot"),
                        allows_session_path: Rc::new(|| false),
                    }),
                );
                let ro_panels = registry.list_panels_for_caller(Some(kernel), false, Some(p_ro));
                assert!(ro_panels[0].ready, "{ro_panels:?}");
                assert_eq!(ro_panels[0].methods, vec!["ops.snapshot"], "{ro_panels:?}");

                // Peer granted `snapshot` + `inspect` + primary `control`: primary is omitted cleanly!
                let p_insp = kernel.open_owner("peer-insp", "user").unwrap();
                kernel.set_caller_access(
                    p_insp,
                    Some(mare_kernel::CallerAccess {
                        is_peer: true,
                        allows: Rc::new(|svc, m, acc| {
                            svc == "ops" && matches!(m, "snapshot" | "inspect" | "control") && acc != "primary"
                        }),
                        allows_session_path: Rc::new(|| false),
                    }),
                );
                let insp_panels = registry.list_panels_for_caller(Some(kernel), false, Some(p_insp));
                assert!(insp_panels[0].ready, "{insp_panels:?}");
                assert_eq!(insp_panels[0].methods, vec!["ops.inspect", "ops.snapshot"], "{insp_panels:?}");

                // Peer granted optional `inspect` WITHOUT mandatory `snapshot` -> ready=false, methods=[].
                let p_no_read = kernel.open_owner("peer-no-read", "user").unwrap();
                kernel.set_caller_access(
                    p_no_read,
                    Some(mare_kernel::CallerAccess {
                        is_peer: true,
                        allows: Rc::new(|svc, m, _| svc == "ops" && m == "inspect"),
                        allows_session_path: Rc::new(|| false),
                    }),
                );
                let blocked_panels = registry.list_panels_for_caller(Some(kernel), false, Some(p_no_read));
                assert!(!blocked_panels[0].ready, "{blocked_panels:?}");
                assert!(blocked_panels[0].unavailable_reason.is_some(), "{blocked_panels:?}");
                assert!(blocked_panels[0].methods.is_empty(), "{blocked_panels:?}");
            })
            .await;
    }
}
