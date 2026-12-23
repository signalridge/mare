//! Route/prefix/path normalization and filesystem containment checks. Security-sensitive:
//! every request path and mount directory passes through these helpers.

use std::path::{Component, Path, PathBuf};

use mare_kernel::ServiceCallError;
use mare_shared::web_panel::MARE_RESERVED_NAMESPACE;

use super::service_err;

const RESERVED_PATHS: &[&str] = &["/readyz", "/healthz", "/rpc"];
const ALLOWED_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "ANY"];

fn is_reserved_namespace(path: &str) -> bool {
    path == MARE_RESERVED_NAMESPACE || path.starts_with(&format!("{MARE_RESERVED_NAMESPACE}/"))
}

pub(super) fn normalize_route_method(raw: &str) -> Result<String, ServiceCallError> {
    let up = raw.trim().to_ascii_uppercase();
    if ALLOWED_METHODS.contains(&up.as_str()) {
        Ok(up)
    } else {
        Err(service_err("invalid_route", format!("unsupported HTTP method `{raw}`")))
    }
}

pub(super) fn normalize_route_path(raw: &str) -> Result<String, ServiceCallError> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.contains(['?', '#', '\\']) || trimmed.contains('\0') {
        return Err(service_err("invalid_route", format!("invalid route path `{raw}`")));
    }
    if RESERVED_PATHS.contains(&trimmed) || is_reserved_namespace(trimmed) {
        return Err(service_err("invalid_route", format!("route path `{trimmed}` is reserved")));
    }
    Ok(trimmed.to_string())
}

pub(super) fn normalize_asset_prefix(raw: &str) -> Result<String, ServiceCallError> {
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

pub(super) fn sanitize_prefix_segment(name: &str) -> String {
    name.trim_matches('/').replace('/', "-")
}

pub(super) fn canonicalize_asset_dir(dir: &Path, root_guard: Option<&Path>) -> Result<PathBuf, ServiceCallError> {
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

pub(super) fn normalize_rel_file(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    safe_relative_subpath(trimmed)?;
    Some(trimmed.to_string())
}

pub(super) fn prefix_matches(prefix: &str, req_path: &str) -> bool {
    if prefix == "/" {
        return req_path.starts_with('/');
    }
    req_path == prefix || req_path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
}

pub(super) fn strip_mount_prefix<'a>(prefix: &str, req_path: &'a str) -> &'a str {
    if prefix == "/" {
        req_path.strip_prefix('/').unwrap_or(req_path)
    } else {
        req_path.strip_prefix(prefix).unwrap_or("").trim_start_matches('/')
    }
}

pub(super) fn percent_decode_path(raw: &str) -> Result<String, &'static str> {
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

pub(super) fn safe_relative_subpath(rel: &str) -> Option<PathBuf> {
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

pub(super) fn path_to_forward_slash_rel(path: &Path, base: &Path) -> Option<String> {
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

pub(super) fn safe_asset_display_dir(
    canonical_dir: &Path,
    logical_root: Option<&Path>,
    fallback_input: &Path,
) -> String {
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

pub(super) fn verify_disk_entry(canonical_dir: &Path, entry: &str) -> bool {
    let Some(norm_entry) = normalize_rel_file(entry) else { return false };
    let Some(rel) = safe_relative_subpath(&norm_entry) else { return false };
    let candidate = canonical_dir.join(rel);
    let Ok(canon) = dunce::canonicalize(&candidate) else { return false };
    canon.starts_with(canonical_dir)
        && canon.is_file()
        && path_to_forward_slash_rel(&canon, canonical_dir).is_some_and(|rel_canon| rel_canon == norm_entry)
}
