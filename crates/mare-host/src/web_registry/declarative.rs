//! Declarative `web = { dir }` mounts: candidate collection from plugin definitions and package
//! manifests, same-source merging, build verification and provenance classification.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use mare_kernel::{Kernel, Origin};
use mare_plugin_manager::{ContentHashStatus, PackageProvenance, TagVerification};
use mare_shared::web_panel::PanelSpecV1;

use crate::web_assets::{VerifiedAssetIndex, index_dist_dir_unmanifested, verify_build_manifest_and_index};

use super::paths::{canonicalize_asset_dir, normalize_asset_prefix, safe_asset_display_dir, sanitize_prefix_segment};
use super::{PanelConflictDiagnostic, PreparedMountRegistration, ProvenanceStatus, WebRegistry};

impl WebRegistry {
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
