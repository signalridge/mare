//! Static asset request resolution: the sendable [`PreparedAsset`] captured on the LocalSet, its
//! blocking-thread resolution, and the active-mount recheck.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use mare_shared::web_panel::{
    MARE_ASSETS_V1_PREFIX, MARE_RESERVED_NAMESPACE, is_valid_sha256_hex, validate_normalized_relative_path,
};

use crate::web_assets::{MAX_STATIC_FILE_BYTES, content_type_for, stream_file_sha256, strong_etag_from_raw};

use super::paths::{
    path_to_forward_slash_rel, percent_decode_path, prefix_matches, safe_relative_subpath, strip_mount_prefix,
};
use super::{AssetCachePolicy, AssetResolve, WebRegistry};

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
