//! Static asset mounts: listing, registration (runtime and declarative inserts) and removal.

use std::collections::BTreeSet;
use std::path::Path;

use mare_kernel::ServiceCallError;
use mare_plugin_manager::ContentHashStatus;

use super::paths::{canonicalize_asset_dir, normalize_asset_prefix, normalize_rel_file, safe_asset_display_dir};
use super::{
    MAX_ASSETS, PreparedMountRegistration, ProvenanceStatus, RegisterAssetsArgs, RegisteredAsset, WebRegistry,
    service_err,
};

impl WebRegistry {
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

    /// Register a static asset directory mount under `args.prefix`.
    pub fn register_assets(&self, args: RegisterAssetsArgs<'_>) -> Result<String, ServiceCallError> {
        self.register_assets_with_logical_root(args, None)
    }

    pub(super) fn register_assets_with_logical_root(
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

    pub(super) fn insert_registered_asset(
        &self,
        input: PreparedMountRegistration<'_>,
    ) -> Result<String, ServiceCallError> {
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
