//! Web panels: runtime registration, caller-scoped listing, readiness fingerprints and
//! HostManager-wide conflict reconciliation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mare_kernel::{Kernel, ServiceCallError};
use mare_shared::web_panel::{MARE_ASSETS_V1_PREFIX, MAX_PANELS_PER_PLUGIN, PanelSpecV1};

use super::paths::{
    canonicalize_asset_dir, normalize_asset_prefix, normalize_rel_file, sanitize_prefix_segment, verify_disk_entry,
};
use super::{
    MAX_RUNTIME_PANELS, PanelConflictDiagnostic, PanelReadinessFingerprint, RegisteredAsset, RegisteredRuntimePanel,
    WebPanelInfo, WebRegistry, service_err,
};

impl WebRegistry {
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
    /// `(order, plugin, panel_id)`, gating `requires_services` against `kernel`.
    pub fn list_panels(&self, kernel: Option<&Kernel>) -> Vec<WebPanelInfo> {
        self.list_panels_for_caller(kernel, None)
    }

    /// Evaluate and list all panels for a specific caller `ctx_id` (checking peer/owner `CallerAccess`
    /// policies on `kernel` when `caller` is `Some(ctx_id)`).
    pub fn list_panels_for_caller(&self, kernel: Option<&Kernel>, caller: Option<u64>) -> Vec<WebPanelInfo> {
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
                let (ready, unavailable_reason, methods) = eval_panel_for_caller(panel, kernel, caller);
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
            let (ready, unavailable_reason, methods) = eval_panel_for_caller(&rp.spec, kernel, caller);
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

    /// Service/method pair gating RPC panel-list queries and `webserver/panels-changed` delivery.
    pub fn panel_list_contract(&self) -> (&'static str, &'static str) {
        ("webserver", "list_panels")
    }

    /// Caller-scoped readiness snapshot `(plugin, panel_id, ready, unavailable_reason, methods)` used
    /// by RPC change tracking so capability grants/revocations trigger `webserver/panels-changed`.
    pub fn panel_readiness_fingerprint_for_caller(
        &self,
        kernel: Option<&Kernel>,
        caller: Option<u64>,
    ) -> Vec<PanelReadinessFingerprint> {
        self.list_panels_for_caller(kernel, caller)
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

    pub(super) fn runtime_panel_entries_for_asset(&self, asset: &RegisteredAsset) -> BTreeSet<String> {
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
    pub(super) fn reconcile_global_panels(&self) -> Vec<PanelConflictDiagnostic> {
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

pub(super) fn find_asset_for_runtime_panel<'a>(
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

pub(super) fn resolve_panel_entry_url(
    asset: Option<&RegisteredAsset>,
    deferred_prefix: Option<&str>,
    entry: &str,
) -> String {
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
    caller: Option<u64>,
) -> (bool, Option<String>, Vec<String>) {
    let mut reasons = Vec::new();
    if !panel.requires_services.is_empty() {
        match kernel {
            Some(k) => {
                for req in &panel.requires_services {
                    if let Err(reason) = k.check_service_requirement_for_rpc_caller(
                        &req.service,
                        &req.methods,
                        &req.capabilities,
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
