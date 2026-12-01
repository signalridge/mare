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
    MARE_ASSETS_V1_PREFIX, MARE_RESERVED_NAMESPACE, PanelSpecV1, is_valid_sha256_hex, validate_normalized_relative_path,
};

use crate::web_assets::{
    MAX_STATIC_FILE_BYTES, VerifiedAssetIndex, content_type_for, index_dist_dir_unmanifested, stream_file_sha256,
    strong_etag_from_raw, verify_build_manifest_and_index,
};

const MAX_ROUTES: usize = 256;
const MAX_ASSETS: usize = 64;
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
    pub raw_dir: String,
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
        bytes: Vec<u8>,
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

/// Host-wide HTTP route & static asset registry shared across sessions in one [`crate::HostManager`].
pub struct WebRegistry {
    listener: RefCell<WebListenerInfo>,
    routes: RefCell<Vec<RegisteredRoute>>,
    assets: RefCell<Vec<RegisteredAsset>>,
    hosts: RefCell<BTreeMap<u64, Weak<KernelInner>>>,
    same_source_conflicts: RefCell<BTreeMap<u64, Vec<PanelConflictDiagnostic>>>,
    panel_conflicts: RefCell<Vec<PanelConflictDiagnostic>>,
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
            hosts: RefCell::new(BTreeMap::new()),
            same_source_conflicts: RefCell::new(BTreeMap::new()),
            panel_conflicts: RefCell::new(Vec::new()),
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
    pub fn assets_snapshot(&self) -> Vec<RegisteredAsset> {
        self.assets.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn tracked_host_count(&self) -> usize {
        self.hosts.borrow().len()
    }

    /// Remove all routes and decrement asset ownership for a shutting-down host instance.
    pub fn remove_host(&self, host_id: u64) {
        self.routes.borrow_mut().retain(|r| r.host_id != host_id);
        {
            let mut assets = self.assets.borrow_mut();
            for a in assets.iter_mut() {
                a.owners.remove(&host_id);
            }
            assets.retain(|a| !a.owners.is_empty());
        }
        self.hosts.borrow_mut().remove(&host_id);
        self.same_source_conflicts.borrow_mut().remove(&host_id);
        self.reconcile_global_panels();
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
                    "dir": a.raw_dir,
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
        let prefix = normalize_asset_prefix(args.prefix)?;
        let canonical_dir = canonicalize_asset_dir(args.dir, args.root_guard)?;
        let (commit, dirty) = mare_plugin_manager::dir_git_provenance(&canonical_dir);
        let input = PreparedMountRegistration {
            prefix,
            canonical_dir,
            raw_dir: args.dir.display().to_string(),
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
        self.insert_registered_asset(input)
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
            existing.raw_dir = input.raw_dir;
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
            raw_dir: input.raw_dir,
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
        let removed = {
            let mut assets = self.assets.borrow_mut();
            let before = assets.len();
            assets.retain(|a| a.asset_id != asset_id);
            assets.len() != before
        };
        if removed {
            self.reconcile_global_panels();
        }
        removed
    }

    /// Recompute HostManager-wide panel uniqueness across all active mounts and synchronize
    /// published `panels`, `panel_conflicts`, and active kernels' conflict problem lines.
    fn reconcile_global_panels(&self) -> Vec<PanelConflictDiagnostic> {
        let mut counts_by_key: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut host_declared_keys: BTreeMap<u64, BTreeSet<(String, String)>> = BTreeMap::new();
        let mut cross_mount_conflicts: Vec<PanelConflictDiagnostic> = Vec::new();
        let mut all_conflicts: Vec<PanelConflictDiagnostic> = Vec::new();
        let mut seen_same_source: BTreeSet<(String, String, String)> = BTreeSet::new();

        {
            let mut assets = self.assets.borrow_mut();
            for asset in assets.iter() {
                if asset.integrity_error.is_some() {
                    continue;
                }
                let Some(plugin) = asset.plugin.as_deref() else { continue };
                for panel in &asset.declared_panels {
                    let key = (plugin.to_string(), panel.panel_id.clone());
                    *counts_by_key.entry(key.clone()).or_default() += 1;
                    for &owner in &asset.owners {
                        host_declared_keys.entry(owner).or_default().insert(key.clone());
                    }
                }
            }

            let mut poisoned: BTreeSet<(String, String)> = BTreeSet::new();
            for conflict in self.same_source_conflicts.borrow().values().flatten() {
                if seen_same_source.insert((
                    conflict.plugin.clone(),
                    conflict.panel_id.clone(),
                    conflict.message.clone(),
                )) {
                    all_conflicts.push(conflict.clone());
                }
            }
            for ((plugin, panel_id), count) in counts_by_key {
                if count > 1 {
                    poisoned.insert((plugin.clone(), panel_id.clone()));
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
                    asset
                        .declared_panels
                        .iter()
                        .filter(|p| !poisoned.contains(&(plugin.to_string(), p.panel_id.clone())))
                        .cloned()
                        .collect()
                } else {
                    asset.declared_panels.clone()
                };
                if asset.panels != new_panels {
                    asset.panels = new_panels;
                    asset.asset_epoch = self.alloc_id("epoch");
                }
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
                            raw_dir: target,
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
                                            raw_dir: target,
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
                        raw_dir: target,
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
                mare_plugin_manager::package_provenance(config, pname, manifest_release_tag.as_deref())
            });

            let (content_hash, content_hash_status, commit, locked_commit, branch, local, dirty, release_tag, tag_ver) =
                if let Some(prov) = pkg_prov {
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
                    let (commit, dirty) = mare_plugin_manager::dir_git_provenance(&mount.plugin_root);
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
                raw_dir: mount.raw_dir.display().to_string(),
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
        && existing.raw_dir == input.raw_dir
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
    raw_dir: String,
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
    raw_dir: PathBuf,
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
    raw_dir: PathBuf,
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
            raw_dir: first.raw_dir,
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
        content_type: &'static str,
        content_length: u64,
        etag: String,
        cache_control: &'static str,
        is_panel_entry: bool,
        bytes: bytes::Bytes,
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
}

/// Resolve the filesystem path, permissions, file type, size limit, and (for `GET`) file bytes
/// for a [`PreparedAsset`] on a blocking thread.
pub fn resolve_prepared_asset(prepared: PreparedAsset) -> AssetResolve {
    use std::io::Read;

    match prepared {
        PreparedAsset::VerifiedSnapshot {
            content_type,
            content_length,
            etag,
            dist_digest,
            cache_control,
            is_panel_entry,
            bytes,
            head_only,
            ..
        } => AssetResolve::File {
            content_type,
            content_length,
            etag,
            dist_digest,
            cache_control,
            is_panel_entry,
            bytes: if head_only { Vec::new() } else { bytes.to_vec() },
            head_only,
        },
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
            let rel_norm = final_path
                .strip_prefix(&canonical_dir)
                .ok()
                .map(|p| {
                    p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
                })
                .unwrap_or_default();
            let is_panel_entry = panel_entries.contains(&rel_norm);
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
                    bytes: Vec::new(),
                    head_only: true,
                };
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
            AssetResolve::File {
                content_type,
                content_length: bytes.len() as u64,
                etag,
                dist_digest,
                cache_control,
                is_panel_entry,
                bytes,
                head_only: false,
            }
        }
    }
}

impl WebRegistry {
    /// Validate mount prefix, reserved immutable namespace, HTTP method, and decoded relative path.
    pub fn prepare_asset_lookup(&self, method: &str, req_path: &str) -> Result<PreparedAsset, AssetResolve> {
        let head_only = method.eq_ignore_ascii_case("HEAD");
        let is_get_or_head = head_only || method.eq_ignore_ascii_case("GET");

        if req_path == MARE_RESERVED_NAMESPACE || req_path.starts_with(&format!("{MARE_RESERVED_NAMESPACE}/")) {
            let Some(rest) = req_path.strip_prefix(MARE_ASSETS_V1_PREFIX) else {
                return Err(AssetResolve::NotMatched);
            };
            if !is_get_or_head {
                return Err(AssetResolve::MethodNotAllowed);
            }
            let Some((dist_hex, raw_rel)) = rest.split_once('/') else {
                return Err(AssetResolve::NotFound);
            };
            let decoded_rel = match percent_decode_path(raw_rel) {
                Ok(s) => s,
                Err(msg) => return Err(AssetResolve::BadRequest(msg)),
            };
            let rel_path = match validate_normalized_relative_path(&decoded_rel) {
                Ok(p) => p,
                Err(_) => return Err(AssetResolve::BadRequest("invalid immutable asset path")),
            };
            if !is_valid_sha256_hex(dist_hex) {
                return Err(AssetResolve::NotFound);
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
                return Err(AssetResolve::NotFound);
            };
            let is_panel_entry = assets
                .iter()
                .filter(|a| {
                    a.integrity_error.is_none() && a.verified_index.as_ref().is_some_and(|idx| idx.dist_hex == dist_hex)
                })
                .any(|a| a.security_panel_entries.contains(&rel_path));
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
                content_type: entry.content_type,
                content_length: entry.size,
                etag: entry.etag.clone(),
                cache_control,
                is_panel_entry,
                bytes: entry.bytes.clone(),
                head_only,
            });
        }

        let mount = {
            let assets = self.assets.borrow();
            assets.iter().filter(|a| prefix_matches(&a.prefix, req_path)).max_by_key(|a| a.prefix.len()).cloned()
        };
        let Some(mount) = mount else { return Err(AssetResolve::NotMatched) };
        if !is_get_or_head {
            return Err(AssetResolve::MethodNotAllowed);
        }
        if mount.integrity_error.is_some() {
            return Err(AssetResolve::NotFound);
        }
        let rel_raw = strip_mount_prefix(&mount.prefix, req_path);
        let rel_decoded = match percent_decode_path(rel_raw) {
            Ok(s) => s,
            Err(msg) => return Err(AssetResolve::BadRequest(msg)),
        };
        let candidate_rel = if rel_decoded.is_empty() || rel_decoded.ends_with('/') {
            format!("{rel_decoded}{}", mount.index)
        } else {
            rel_decoded.clone()
        };
        let safe_rel = match safe_relative_subpath(&candidate_rel) {
            Some(p) => p,
            None => return Err(AssetResolve::BadRequest("invalid asset path")),
        };
        let panel_entries = mount.security_panel_entries.clone();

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
                        return Err(AssetResolve::NotFound);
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
                content_type: entry.content_type,
                content_length: entry.size,
                etag: entry.etag.clone(),
                cache_control,
                is_panel_entry,
                bytes: entry.bytes.clone(),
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

    /// Verify on the LocalSet that `(expected_asset_id, expected_asset_epoch, expected_dist_digest)`
    /// is still the active winning mount for `req_path`.
    pub fn asset_still_active(
        &self,
        req_path: &str,
        expected_asset_id: &str,
        expected_asset_epoch: &str,
        expected_dist_digest: Option<&str>,
    ) -> bool {
        let assets = self.assets.borrow();
        if let Some(rest) = req_path.strip_prefix(MARE_ASSETS_V1_PREFIX) {
            let Some((dist_hex, _)) = rest.split_once('/') else {
                return false;
            };
            return assets.iter().any(|a| {
                a.asset_id == expected_asset_id
                    && a.asset_epoch == expected_asset_epoch
                    && a.dist_digest.as_deref() == expected_dist_digest
                    && a.integrity_error.is_none()
                    && a.verified_index.as_ref().is_some_and(|idx| idx.dist_hex == dist_hex)
            });
        }
        assets.iter().filter(|a| prefix_matches(&a.prefix, req_path)).max_by_key(|a| a.prefix.len()).is_some_and(|a| {
            a.asset_id == expected_asset_id
                && a.asset_epoch == expected_asset_epoch
                && a.dist_digest.as_deref() == expected_dist_digest
                && a.integrity_error.is_none()
        })
    }

    /// Resolve a static asset HTTP request against registered mounts (longest prefix wins).
    pub fn resolve_asset(&self, method: &str, req_path: &str) -> AssetResolve {
        match self.prepare_asset_lookup(method, req_path) {
            Ok(prepared) => resolve_prepared_asset(prepared),
            Err(early) => early,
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

/// Install `mare.webserver` primitives onto `mare` for the built-in `webserver` service plugin.
pub(crate) fn install_lua(
    lua: &Lua,
    mare: &Table,
    registry: Rc<WebRegistry>,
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
                .register_assets(RegisterAssetsArgs {
                    prefix: &prefix,
                    dir: &resolved_dir,
                    root_guard: None,
                    index: index.as_deref(),
                    fallback: fallback.as_deref(),
                    host_id,
                    owner_session_id: sid_a.clone(),
                    plugin: owner_name,
                    declarative: false,
                })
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
                raw_dir: "dist".to_string(),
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
}
