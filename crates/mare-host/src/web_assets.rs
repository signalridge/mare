//! Verified static web asset indexing, `web-build.json` (schema v1) validation,
//! and canonical `mare-dist-v1` digest computation.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use mare_shared::web_panel::{
    MAX_BUILD_MANIFEST_BYTES, MAX_DIST_FILES, MAX_DIST_TOTAL_BYTES, is_valid_git_oid, is_valid_sha256_digest,
    validate_normalized_relative_path,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum size in bytes of any individual static web asset.
pub const MAX_STATIC_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Supported `web-build.json` schema version.
pub const WEB_BUILD_SCHEMA_VERSION: u32 = 1;

/// Canonical digest domain prefix for `mare-dist-v1`.
const DIST_DIGEST_PREFIX: &[u8] = b"mare-dist-v1\0";

/// One entry in `web-build.json` (`files[]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebBuildFileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// Parsed `web-build.json` v1 build manifest sitting alongside `dist/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebBuildManifest {
    pub schema_version: u32,
    pub plugin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_tag: Option<String>,
    pub dist_digest: String,
    pub files: Vec<WebBuildFileEntry>,
}

/// Minimum uncompressed byte length before applying HTTP gzip compression.
pub const GZIP_MIN_BODY_BYTES: usize = 256;

/// Verified immutable static asset file held in a generation snapshot.
#[derive(Clone, Debug)]
pub struct VerifiedAssetEntry {
    pub path: String,
    pub size: u64,
    pub raw_sha256: [u8; 32],
    pub sha256_hex: String,
    pub etag: String,
    pub content_type: &'static str,
    pub bytes: Bytes,
    pub gzip_bytes: Arc<OnceLock<Option<Bytes>>>,
}

/// Whether `content_type` represents a compressible static text asset.
pub fn is_compressible_content_type(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    mime.starts_with("text/") || matches!(mime, "application/javascript" | "application/json" | "image/svg+xml")
}

/// Gzip-compress `raw` when at least [`GZIP_MIN_BODY_BYTES`] and strictly smaller than `raw`.
pub fn compress_gzip_if_smaller(raw: &[u8]) -> Option<Bytes> {
    if raw.len() < GZIP_MIN_BODY_BYTES {
        return None;
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(raw.len() / 2), flate2::Compression::fast());
    encoder.write_all(raw).ok()?;
    let compressed = encoder.finish().ok()?;
    (compressed.len() < raw.len()).then(|| Bytes::from(compressed))
}

/// Verified immutable snapshot of all files in a static asset mount.
#[derive(Clone, Debug)]
pub struct VerifiedAssetIndex {
    pub dist_digest: String,
    pub dist_hex: String,
    pub files: BTreeMap<String, VerifiedAssetEntry>,
    pub total_bytes: u64,
}

/// Map a static file extension to its canonical HTTP `Content-Type`.
pub fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("map") => "application/json; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("pdf") => "application/pdf",
        Some("webm") => "video/webm",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Compute the canonical `mare-dist-v1` digest (`sha256:<64hex>`) for a file set.
///
/// Entries are sorted ascending by UTF-8 relative path bytes and hashed as:
/// `SHA256("mare-dist-v1\0" || u32be(path_bytes.len) || path_bytes || u64be(size) || raw_sha256_32)`.
pub fn compute_dist_digest<'a>(entries: impl IntoIterator<Item = (&'a str, u64, &'a [u8; 32])>) -> String {
    let mut sorted: Vec<(&'a str, u64, &'a [u8; 32])> = entries.into_iter().collect();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut hasher = Sha256::new();
    hasher.update(DIST_DIGEST_PREFIX);
    for (path, size, raw_sha256) in sorted {
        let len_u32 = u32::try_from(path.len()).expect("normalized path length fits in u32");
        hasher.update(len_u32.to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update(size.to_be_bytes());
        hasher.update(raw_sha256);
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Format a strong ETag `"sha256-<hex>"` from a 32-byte SHA-256 digest.
pub fn strong_etag_from_raw(raw_sha256: &[u8; 32]) -> (String, String) {
    let hex = hex::encode(raw_sha256);
    let etag = format!("\"sha256-{hex}\"");
    (hex, etag)
}

/// Compute the strong ETag `"sha256-<hex>"` by streaming a file in fixed chunks.
pub fn stream_file_sha256(file: &mut std::fs::File, limit: u64) -> Result<([u8; 32], u64), String> {
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            return Err("file exceeds maximum allowed static asset size".to_string());
        }
        hasher.update(&buf[..n]);
    }
    let raw: [u8; 32] = hasher.finalize().into();
    Ok((raw, total))
}

fn walk_and_hash_dist_dir(canonical_dir: &Path) -> Result<(BTreeMap<String, VerifiedAssetEntry>, u64), String> {
    let mut files = BTreeMap::new();
    let mut seen_folded = BTreeSet::new();
    let mut stack: Vec<(std::path::PathBuf, String)> = vec![(canonical_dir.to_path_buf(), String::new())];
    let mut total_bytes: u64 = 0;

    while let Some((cur_dir, prefix)) = stack.pop() {
        let rd = std::fs::read_dir(&cur_dir)
            .map_err(|e| format!("cannot read web asset directory {}: {e}", cur_dir.display()))?;
        let mut dir_entries = Vec::new();
        for item in rd {
            let entry = item.map_err(|e| format!("cannot iterate {}: {e}", cur_dir.display()))?;
            dir_entries.push(entry.path());
        }
        dir_entries.sort();

        for path in dir_entries {
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot stat web asset {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!("symlinks are not allowed in verified web assets: {}", path.display()));
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| format!("non-UTF-8 file name in web assets: {}", path.display()))?;
            let rel = if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
            validate_normalized_relative_path(&rel)?;

            let folded = rel.to_lowercase();
            if !seen_folded.insert(folded) {
                return Err(format!("platform path alias collision in web assets: `{rel}`"));
            }

            if meta.is_dir() {
                stack.push((path, rel));
                continue;
            }
            if !meta.is_file() {
                return Err(format!("non-regular file in verified web assets: `{rel}`"));
            }
            if files.len() >= MAX_DIST_FILES {
                return Err(format!("web assets exceed maximum of {MAX_DIST_FILES} files"));
            }
            if meta.len() > MAX_STATIC_FILE_BYTES {
                return Err(format!("web asset `{rel}` exceeds {MAX_STATIC_FILE_BYTES} byte limit"));
            }
            if total_bytes.saturating_add(meta.len()) > MAX_DIST_TOTAL_BYTES {
                return Err(format!("web assets exceed {MAX_DIST_TOTAL_BYTES} byte total limit"));
            }

            let mut file = std::fs::File::open(&path).map_err(|e| format!("cannot open web asset `{rel}`: {e}"))?;
            let open_meta = file.metadata().map_err(|e| format!("cannot stat opened web asset `{rel}`: {e}"))?;
            if !open_meta.is_file() {
                return Err(format!("web asset `{rel}` is not a regular file"));
            }
            let mut buf = Vec::with_capacity(open_meta.len().min(MAX_STATIC_FILE_BYTES) as usize);
            (&mut file)
                .take(MAX_STATIC_FILE_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("cannot read web asset `{rel}`: {e}"))?;
            let actual_size = buf.len() as u64;
            if actual_size > MAX_STATIC_FILE_BYTES {
                return Err(format!("web asset `{rel}` exceeds {MAX_STATIC_FILE_BYTES} byte limit"));
            }
            total_bytes = total_bytes.saturating_add(actual_size);
            if total_bytes > MAX_DIST_TOTAL_BYTES {
                return Err(format!("web assets exceed {MAX_DIST_TOTAL_BYTES} byte total limit"));
            }

            let raw_sha256: [u8; 32] = Sha256::digest(&buf).into();
            let (sha256_hex, etag) = strong_etag_from_raw(&raw_sha256);
            let content_type = content_type_for(Path::new(&rel));
            files.insert(
                rel.clone(),
                VerifiedAssetEntry {
                    path: rel,
                    size: actual_size,
                    raw_sha256,
                    sha256_hex,
                    etag,
                    content_type,
                    bytes: Bytes::from(buf),
                    gzip_bytes: Arc::new(OnceLock::new()),
                },
            );
        }
    }

    Ok((files, total_bytes))
}

fn verify_no_symlink_components(root: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let mut cur = root.to_path_buf();
    for seg in rel.split('/') {
        cur.push(seg);
        let meta =
            std::fs::symlink_metadata(&cur).map_err(|e| format!("cannot stat build manifest path `{rel}`: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("build manifest `{rel}` must not traverse or be a symlink"));
        }
    }
    Ok(cur)
}

fn validate_build_manifest_schema<'a>(
    manifest: &'a WebBuildManifest,
    expected_plugin: &str,
) -> Result<BTreeMap<String, &'a WebBuildFileEntry>, String> {
    if manifest.schema_version != WEB_BUILD_SCHEMA_VERSION {
        return Err(format!(
            "unsupported web-build.json schema_version {}; expected {WEB_BUILD_SCHEMA_VERSION}",
            manifest.schema_version
        ));
    }
    if manifest.plugin.trim().is_empty() || manifest.plugin != expected_plugin {
        return Err(format!(
            "web-build.json plugin `{}` does not match owning plugin `{expected_plugin}`",
            manifest.plugin
        ));
    }
    if let Some(sc) = &manifest.source_commit
        && !is_valid_git_oid(sc)
    {
        return Err(format!("web-build.json has invalid source_commit `{sc}`"));
    }
    if let Some(tag) = &manifest.release_tag
        && (tag.trim().is_empty() || *tag != tag.trim() || tag.chars().any(char::is_control))
    {
        return Err("web-build.json has invalid release_tag".to_string());
    }
    if !is_valid_sha256_digest(&manifest.dist_digest) {
        return Err(format!("web-build.json has invalid dist_digest `{}`", manifest.dist_digest));
    }
    if manifest.files.len() > MAX_DIST_FILES {
        return Err(format!("web-build.json exceeds maximum of {MAX_DIST_FILES} files"));
    }

    let mut manifest_files = BTreeMap::new();
    let mut seen_folded = BTreeSet::new();
    for entry in &manifest.files {
        validate_normalized_relative_path(&entry.path)?;
        if !is_valid_sha256_digest(&entry.sha256) {
            return Err(format!("web-build.json entry `{}` has invalid sha256 `{}`", entry.path, entry.sha256));
        }
        if entry.size > MAX_STATIC_FILE_BYTES {
            return Err(format!(
                "web-build.json entry `{}` size {} exceeds {MAX_STATIC_FILE_BYTES}",
                entry.path, entry.size
            ));
        }
        let folded = entry.path.to_lowercase();
        if !seen_folded.insert(folded) {
            return Err(format!("web-build.json has duplicate or colliding path `{}`", entry.path));
        }
        if manifest_files.insert(entry.path.clone(), entry).is_some() {
            return Err(format!("web-build.json has duplicate path `{}`", entry.path));
        }
    }
    Ok(manifest_files)
}

/// Load and strictly verify `web-build.json` 1:1 against `canonical_dist_dir`.
pub fn verify_build_manifest_and_index(
    plugin_root: &Path,
    canonical_dist_dir: &Path,
    build_manifest_rel: &str,
    expected_plugin: &str,
) -> Result<(WebBuildManifest, VerifiedAssetIndex), String> {
    let rel = validate_normalized_relative_path(build_manifest_rel)?;
    let canon_root = dunce::canonicalize(plugin_root).map_err(|e| format!("cannot resolve plugin root: {e}"))?;
    let manifest_path = verify_no_symlink_components(&canon_root, &rel)?;
    let canon_manifest =
        dunce::canonicalize(&manifest_path).map_err(|e| format!("cannot resolve build manifest `{rel}`: {e}"))?;
    if !canon_manifest.starts_with(&canon_root) {
        return Err(format!("build manifest `{rel}` escapes plugin root"));
    }
    if canon_manifest.starts_with(canonical_dist_dir) {
        return Err(format!("build manifest `{rel}` must live outside web.dir"));
    }
    let meta =
        std::fs::symlink_metadata(&canon_manifest).map_err(|e| format!("cannot stat build manifest `{rel}`: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("build manifest `{rel}` must be a regular file"));
    }
    if meta.len() > MAX_BUILD_MANIFEST_BYTES as u64 {
        return Err(format!("build manifest `{rel}` exceeds {MAX_BUILD_MANIFEST_BYTES} byte limit"));
    }

    let mut raw_bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(&canon_manifest)
        .map_err(|e| format!("cannot open build manifest `{rel}`: {e}"))?
        .take(MAX_BUILD_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("cannot read build manifest `{rel}`: {e}"))?;
    if raw_bytes.len() > MAX_BUILD_MANIFEST_BYTES {
        return Err(format!("build manifest `{rel}` exceeds {MAX_BUILD_MANIFEST_BYTES} byte limit"));
    }

    let manifest: WebBuildManifest =
        serde_json::from_slice(&raw_bytes).map_err(|e| format!("invalid web-build.json `{rel}`: {e}"))?;
    let manifest_files = validate_build_manifest_schema(&manifest, expected_plugin)?;
    let (disk_files, total_bytes) = walk_and_hash_dist_dir(canonical_dist_dir)?;

    for path in disk_files.keys() {
        if !manifest_files.contains_key(path) {
            return Err(format!("web-build.json missing extra file on disk: `{path}`"));
        }
    }
    for (path, expected) in &manifest_files {
        let Some(actual) = disk_files.get(path) else {
            return Err(format!("web-build.json lists missing file: `{path}`"));
        };
        if actual.size != expected.size {
            return Err(format!("size mismatch for `{path}`: manifest {}, disk {}", expected.size, actual.size));
        }
        let actual_digest = format!("sha256:{}", actual.sha256_hex);
        if actual_digest != expected.sha256 {
            return Err(format!("sha256 mismatch for `{path}`: manifest {}, disk {actual_digest}", expected.sha256));
        }
    }

    let computed_digest = compute_dist_digest(disk_files.values().map(|e| (e.path.as_str(), e.size, &e.raw_sha256)));
    if computed_digest != manifest.dist_digest {
        return Err(format!("dist_digest mismatch: manifest {}, computed {computed_digest}", manifest.dist_digest));
    }
    let dist_hex = computed_digest.strip_prefix("sha256:").expect("sha256 prefix").to_string();
    Ok((manifest, VerifiedAssetIndex { dist_digest: computed_digest, dist_hex, files: disk_files, total_bytes }))
}

/// Build an immutable verified file index directly from `canonical_dist_dir` (for local dev / unmanifested mounts).
pub fn index_dist_dir_unmanifested(canonical_dist_dir: &Path) -> Result<VerifiedAssetIndex, String> {
    let (disk_files, total_bytes) = walk_and_hash_dist_dir(canonical_dist_dir)?;
    let dist_digest = compute_dist_digest(disk_files.values().map(|e| (e.path.as_str(), e.size, &e.raw_sha256)));
    let dist_hex = dist_digest.strip_prefix("sha256:").expect("sha256 prefix").to_string();
    Ok(VerifiedAssetIndex { dist_digest, dist_hex, files: disk_files, total_bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared empty-tree canonical `mare-dist-v1` golden vector:
    /// `SHA256("mare-dist-v1\0")`
    pub(crate) const EMPTY_TREE_GOLDEN_DIGEST: &str =
        "sha256:9eb52ef1e7aaac977683e269968ced9ab06c4486c1d454d8ca14a3c368bc8f4a";

    /// Shared 5-file UTF-8 sorted canonical `mare-dist-v1` golden vector (matches the web build manifest generator).
    /// Note UTF-8 byte order puts `"utf8/！.txt"` (0xEF 0xBC 0x81) BEFORE `"utf8/😀.txt"` (0xF0 0x9F 0x98 0x80).
    pub(crate) const MULTI_FILE_GOLDEN_DIGEST: &str =
        "sha256:6b1fe741e02f6b435d4fa40b584a29dd84519da48e69a5eb547bde156532d0ad";

    #[test]
    fn golden_dist_digest_empty_and_multifile_vectors() {
        // 1. Empty tree vector: SHA256("mare-dist-v1\0")
        let expected_empty = format!("sha256:{}", hex::encode(Sha256::digest(b"mare-dist-v1\0")));
        assert_eq!(expected_empty, EMPTY_TREE_GOLDEN_DIGEST);
        assert_eq!(compute_dist_digest(std::iter::empty()), EMPTY_TREE_GOLDEN_DIGEST);

        // Verify empty dist directory + empty files[] manifest matches EMPTY_TREE_GOLDEN_DIGEST
        let empty_root = tempfile::tempdir().unwrap();
        let empty_dist = empty_root.path().join("dist");
        std::fs::create_dir_all(&empty_dist).unwrap();
        std::fs::write(
            empty_root.path().join("web-build.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "plugin": "empty-plugin",
                "dist_digest": EMPTY_TREE_GOLDEN_DIGEST,
                "files": []
            }))
            .unwrap(),
        )
        .unwrap();
        let canon_empty_dist = dunce::canonicalize(&empty_dist).unwrap();
        let (_, empty_idx) =
            verify_build_manifest_and_index(empty_root.path(), &canon_empty_dist, "web-build.json", "empty-plugin")
                .unwrap();
        assert_eq!(empty_idx.dist_digest, EMPTY_TREE_GOLDEN_DIGEST);
        assert!(empty_idx.files.is_empty());

        // 2. Shared 5-file UTF-8 sorted golden vector (out-of-order input to test UTF-8 byte sorting)
        let files: [(&str, &[u8], &str); 5] = [
            (
                "assets/app.js",
                b"console.log(1);\n",
                "sha256:b603d946eb2b396ca4ecf65c223daff659dbe6f1cfeac235b7c61d3ba6964cae",
            ),
            ("empty.bin", b"", "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (
                "index.html",
                b"<h1>mare</h1>\n",
                "sha256:c2e63c715aa0b074dc0bb2071373431dbaa3cd586af7c84803411d5d2132e084",
            ),
            (
                "utf8/\u{ff01}.txt", // "utf8/！.txt"
                b"fullwidth-bang\n",
                "sha256:7501c0d207e63f9fb09a17a99f387d361db18df40146e24c3107576ae519827d",
            ),
            (
                "utf8/\u{1f600}.txt", // "utf8/😀.txt"
                b"grinning\n",
                "sha256:f8216952c9f75394f2b656fb8bcfe1132bdcdf2d5b029f86cf346a7c499abbf5",
            ),
        ];

        let mut raw_entries: Vec<(&str, u64, [u8; 32])> = Vec::new();
        for (p, b, want_sha) in &files {
            let h: [u8; 32] = Sha256::digest(b).into();
            assert_eq!(format!("sha256:{}", hex::encode(h)), *want_sha);
            raw_entries.push((p, b.len() as u64, h));
        }

        // Reverse order proves UTF-8 byte sorting puts utf8/！.txt (0xEF) before utf8/😀.txt (0xF0)
        let got = compute_dist_digest(raw_entries.iter().rev().map(|(p, sz, h)| (*p, *sz, h)));
        assert_eq!(got, MULTI_FILE_GOLDEN_DIGEST);

        // Verify disk walk + web-build.json verification against the exact 5-file golden vector
        let mf_root = tempfile::tempdir().unwrap();
        let mf_dist = mf_root.path().join("dist");
        std::fs::create_dir_all(mf_dist.join("assets")).unwrap();
        std::fs::create_dir_all(mf_dist.join("utf8")).unwrap();
        let mut json_files = Vec::new();
        for (p, b, want_sha) in files.iter().rev() {
            std::fs::write(mf_dist.join(p), b).unwrap();
            json_files.push(serde_json::json!({ "path": p, "size": b.len(), "sha256": want_sha }));
        }
        std::fs::write(
            mf_root.path().join("web-build.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "plugin": "golden-web",
                "dist_digest": MULTI_FILE_GOLDEN_DIGEST,
                "files": json_files
            }))
            .unwrap(),
        )
        .unwrap();
        let canon_mf_dist = dunce::canonicalize(&mf_dist).unwrap();
        let (_, mf_idx) =
            verify_build_manifest_and_index(mf_root.path(), &canon_mf_dist, "web-build.json", "golden-web").unwrap();
        assert_eq!(mf_idx.dist_digest, MULTI_FILE_GOLDEN_DIGEST);
        assert_eq!(mf_idx.files.len(), 5);
    }

    #[test]
    fn verify_build_manifest_accepts_valid_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dist = root.join("dist");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        std::fs::create_dir_all(dist.join("panels")).unwrap();

        let f1 = b"console.log(\"ok\");\n";
        let f2 = b"<!doctype html><title>demo</title>\n";
        let f3 = b"<html><body>overview</body></html>\n";
        std::fs::write(dist.join("assets/app.js"), f1).unwrap();
        std::fs::write(dist.join("index.html"), f2).unwrap();
        std::fs::write(dist.join("panels/overview.html"), f3).unwrap();

        let expected_digest = compute_dist_digest([
            ("assets/app.js", f1.len() as u64, &Sha256::digest(f1).into()),
            ("index.html", f2.len() as u64, &Sha256::digest(f2).into()),
            ("panels/overview.html", f3.len() as u64, &Sha256::digest(f3).into()),
        ]);
        let entry = |p: &str, bytes: &[u8]| {
            let d = hex::encode(Sha256::digest(bytes));
            serde_json::json!({ "path": p, "size": bytes.len(), "sha256": format!("sha256:{d}") })
        };
        let manifest_json = serde_json::json!({
            "schema_version": 1,
            "plugin": "demo-web",
            "source_commit": "0123456789abcdef0123456789abcdef01234567",
            "release_tag": "v1.0.0",
            "dist_digest": expected_digest,
            "files": [
                entry("panels/overview.html", f3),
                entry("assets/app.js", f1),
                entry("index.html", f2),
            ]
        });
        std::fs::write(root.join("web-build.json"), serde_json::to_vec_pretty(&manifest_json).unwrap()).unwrap();

        let canon_dist = dunce::canonicalize(&dist).unwrap();
        let (parsed, idx) = verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").unwrap();
        assert_eq!(parsed.plugin, "demo-web");
        assert_eq!(idx.dist_digest, expected_digest);
        assert_eq!(idx.files.len(), 3);

        // 1. Extra file on disk fails
        std::fs::write(dist.join("extra.js"), b"bad").unwrap();
        assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err());
        std::fs::remove_file(dist.join("extra.js")).unwrap();

        // 2. Modified byte on disk fails
        std::fs::write(dist.join("assets/app.js"), b"console.log(\"no\");\n").unwrap();
        assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err());
        std::fs::write(dist.join("assets/app.js"), f1).unwrap();

        // 3. Missing file on disk fails
        std::fs::remove_file(dist.join("panels/overview.html")).unwrap();
        assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err());
        std::fs::write(dist.join("panels/overview.html"), f3).unwrap();

        // 4. Platform case-alias collision fails (manifest-level across all platforms, plus dual-file on case-sensitive FS)
        let alias_digest = compute_dist_digest([
            ("INDEX.HTML", f2.len() as u64, &Sha256::digest(f2).into()),
            ("assets/app.js", f1.len() as u64, &Sha256::digest(f1).into()),
            ("index.html", f2.len() as u64, &Sha256::digest(f2).into()),
            ("panels/overview.html", f3.len() as u64, &Sha256::digest(f3).into()),
        ]);
        let mut alias_manifest = manifest_json.clone();
        alias_manifest["dist_digest"] = serde_json::json!(alias_digest);
        alias_manifest["files"].as_array_mut().unwrap().push(entry("INDEX.HTML", f2));
        std::fs::write(root.join("web-build.json"), serde_json::to_vec_pretty(&alias_manifest).unwrap()).unwrap();
        let alias_err = verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").unwrap_err();
        assert!(alias_err.contains("duplicate or colliding path"), "{alias_err}");
        std::fs::write(root.join("web-build.json"), serde_json::to_vec_pretty(&manifest_json).unwrap()).unwrap();

        if !dist.join("INDEX.HTML").exists() {
            std::fs::write(dist.join("INDEX.HTML"), f2).unwrap();
            assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err());
            std::fs::remove_file(dist.join("INDEX.HTML")).unwrap();
        }

        // 5. Symlink in dist fails
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("web-build.json"), dist.join("leak.json")).unwrap();
            assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err());
            std::fs::remove_file(dist.join("leak.json")).unwrap();
        }

        // 6. Plugin mismatch fails
        assert!(verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "other-plugin").is_err());

        // 7. DEL / U+0080..=U+009F control characters in paths and control/empty release_tag fail
        for bad_tag in ["", "   ", "v1.0.0\n", "v1.0.0\r", "v1.0.0\0", "v1.0.0\x7f", "v1.0.0\u{0085}"] {
            let mut bad_m = manifest_json.clone();
            bad_m["release_tag"] = serde_json::json!(bad_tag);
            std::fs::write(root.join("web-build.json"), serde_json::to_vec(&bad_m).unwrap()).unwrap();
            assert!(
                verify_build_manifest_and_index(root, &canon_dist, "web-build.json", "demo-web").is_err(),
                "bad release_tag {bad_tag:?} must fail"
            );
        }
    }

    #[test]
    fn content_type_covers_all_required_media_and_font_types() {
        assert_eq!(content_type_for(Path::new("font.woff2")), "font/woff2");
        assert_eq!(content_type_for(Path::new("font.woff")), "font/woff");
        assert_eq!(content_type_for(Path::new("font.ttf")), "font/ttf");
        assert_eq!(content_type_for(Path::new("font.otf")), "font/otf");
        assert_eq!(content_type_for(Path::new("doc.pdf")), "application/pdf");
        assert_eq!(content_type_for(Path::new("clip.webm")), "video/webm");
        assert_eq!(content_type_for(Path::new("clip.mp4")), "video/mp4");
        assert_eq!(content_type_for(Path::new("blob.unknown")), "application/octet-stream");
    }
}
