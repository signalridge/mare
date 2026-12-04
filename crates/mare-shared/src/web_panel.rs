//! Declarative web panel specification (`PanelSpecV1`), shared bounds, and strict path/identifier validation.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

/// Maximum size in bytes of a `web-build.json` asset manifest.
pub const MAX_BUILD_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of declarative panels a single plugin/package may declare.
pub const MAX_PANELS_PER_PLUGIN: usize = 64;
/// Maximum number of service requirements a single panel may declare.
pub const MAX_SERVICES_PER_PANEL: usize = 64;
/// Maximum number of methods or capabilities per service requirement.
pub const MAX_METHODS_OR_CAPS_PER_SERVICE: usize = 128;
/// Maximum number of files in a verified static web distribution.
pub const MAX_DIST_FILES: usize = 4096;
/// Maximum total byte size of all files in a verified static web distribution.
pub const MAX_DIST_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Reserved host webserver namespace root (un-hijackable by dynamic routes or mounts).
pub const MARE_RESERVED_NAMESPACE: &str = "/_mare";
/// Reserved immutable digest-addressed static asset URL prefix.
pub const MARE_ASSETS_V1_PREFIX: &str = "/_mare/assets/v1/";

/// Known v1 layout slots (unknown valid identifiers are preserved for forward compatibility).
pub const V1_PANEL_SLOTS: &[&str] = &["main", "sidebar", "inspector"];

/// Returns true iff `s` matches `[a-z][a-z0-9_-]{0,63}`.
pub fn is_short_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Validates an optional semantic icon key.
pub fn validate_icon_key(s: &str) -> Result<(), String> {
    if s.is_empty()
        || s.len() > 64
        || !s.as_bytes()[0].is_ascii_alphanumeric()
        || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
    {
        return Err(format!("invalid icon key `{s}`: expected 1..=64 ASCII identifier characters"));
    }
    Ok(())
}

/// Validates a normalized relative file path (used for `build_manifest`, `entry`, and `web-build.json` files).
///
/// Rejects empty paths, absolute paths, Windows drive letters/authorities, schemes, queries,
/// fragments, backslashes, NUL/control characters, percent-encoding ambiguity (`%`), empty
/// segments (`//`, trailing `/`), `.`, and `..`.
pub fn validate_normalized_relative_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 512 {
        return Err("relative path must be 1..=512 bytes".to_string());
    }
    if raw != raw.trim() {
        return Err(format!("relative path `{raw}` must not have leading or trailing whitespace"));
    }
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(format!("relative path `{raw}` contains control characters"));
    }
    if raw.contains(['\\', '?', '#', '%', ':']) {
        return Err(format!("relative path `{raw}` contains forbidden characters (`\\`, `?`, `#`, `%`, `:`)"));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(format!("relative path `{raw}` must not start or end with `/`"));
    }
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("relative path `{raw}` contains invalid segment `{seg}`"));
        }
    }
    Ok(raw.to_string())
}

/// Validates a normalized relative HTML panel entry path.
pub fn validate_normalized_html_entry(raw: &str) -> Result<String, String> {
    let normalized = validate_normalized_relative_path(raw)?;
    let lower = normalized.to_ascii_lowercase();
    if !lower.ends_with(".html") && !lower.ends_with(".htm") {
        return Err(format!("panel entry `{raw}` must be an .html or .htm file"));
    }
    Ok(normalized)
}

/// Returns true iff `hex` is 64 lowercase ASCII hexadecimal digits.
pub fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Returns true iff `s` has the exact format `sha256:<64 lowercase hex chars>`.
pub fn is_valid_sha256_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(is_valid_sha256_hex)
}

/// Returns true iff `s` is a full lowercase SHA-1 (40) or SHA-256 (64) Git OID.
pub fn is_valid_git_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Target scope of a declared web panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelScope {
    #[default]
    Session,
    Host,
}

impl PanelScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Host => "host",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "session" => Some(Self::Session),
            "host" => Some(Self::Host),
            _ => None,
        }
    }
}

/// Service + method/capability requirement declared on a panel.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct PanelServiceRequirement {
    pub service: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPanelServiceRequirement {
    service: String,
    #[serde(default)]
    methods: Vec<String>,
    #[serde(default)]
    optional_methods: Vec<String>,
    #[serde(default)]
    capabilities: Vec<String>,
}

impl<'de> Deserialize<'de> for PanelServiceRequirement {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPanelServiceRequirement::deserialize(deserializer)?;
        let req = Self {
            service: raw.service,
            methods: raw.methods,
            optional_methods: raw.optional_methods,
            capabilities: raw.capabilities,
        };
        req.normalize_and_validate().map_err(serde::de::Error::custom)
    }
}

impl PanelServiceRequirement {
    /// Validates identifiers, rejects wildcards and duplicates, and sorts methods/capabilities.
    pub fn normalize_and_validate(mut self) -> Result<Self, String> {
        if self.service.contains('*') || self.service.contains('?') {
            return Err(format!("service requirement `{}` must not use wildcards", self.service));
        }
        if !is_short_identifier(&self.service) {
            return Err(format!("invalid service name `{}` in requires_services", self.service));
        }
        if self.methods.len() > MAX_METHODS_OR_CAPS_PER_SERVICE {
            return Err(format!(
                "service `{}` exceeds maximum of {MAX_METHODS_OR_CAPS_PER_SERVICE} required methods",
                self.service
            ));
        }
        if self.optional_methods.len() > MAX_METHODS_OR_CAPS_PER_SERVICE {
            return Err(format!(
                "service `{}` exceeds maximum of {MAX_METHODS_OR_CAPS_PER_SERVICE} optional methods",
                self.service
            ));
        }
        if self.capabilities.len() > MAX_METHODS_OR_CAPS_PER_SERVICE {
            return Err(format!(
                "service `{}` exceeds maximum of {MAX_METHODS_OR_CAPS_PER_SERVICE} required capabilities",
                self.service
            ));
        }
        let mut seen_methods = BTreeSet::new();
        for m in &self.methods {
            if m.contains('*') || m.contains('?') {
                return Err(format!("method `{m}` on service `{}` must not use wildcards", self.service));
            }
            if !is_short_identifier(m) {
                return Err(format!("invalid short method name `{m}` on service `{}`", self.service));
            }
            if !seen_methods.insert(m.clone()) {
                return Err(format!("duplicate method `{m}` on service `{}`", self.service));
            }
        }
        let mut seen_optional = BTreeSet::new();
        for m in &self.optional_methods {
            if m.contains('*') || m.contains('?') {
                return Err(format!("optional method `{m}` on service `{}` must not use wildcards", self.service));
            }
            if !is_short_identifier(m) {
                return Err(format!("invalid short optional method name `{m}` on service `{}`", self.service));
            }
            if seen_methods.contains(m) {
                return Err(format!(
                    "method `{m}` on service `{}` cannot appear in both methods and optional_methods",
                    self.service
                ));
            }
            if !seen_optional.insert(m.clone()) {
                return Err(format!("duplicate optional method `{m}` on service `{}`", self.service));
            }
        }
        let mut seen_caps = BTreeSet::new();
        for c in &self.capabilities {
            if c.contains('*') || c.contains('?') {
                return Err(format!("capability `{c}` on service `{}` must not use wildcards", self.service));
            }
            if !is_short_identifier(c) {
                return Err(format!("invalid capability name `{c}` on service `{}`", self.service));
            }
            if !seen_caps.insert(c.clone()) {
                return Err(format!("duplicate capability `{c}` on service `{}`", self.service));
            }
        }
        self.methods = seen_methods.into_iter().collect();
        self.optional_methods = seen_optional.into_iter().collect();
        self.capabilities = seen_caps.into_iter().collect();
        Ok(self)
    }
}

/// Declarative web panel specification (`PanelSpecV1`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct PanelSpecV1 {
    pub panel_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub slot: String,
    pub entry: String,
    #[serde(default)]
    pub scope: PanelScope,
    #[serde(default)]
    pub requires_services: Vec<PanelServiceRequirement>,
    #[serde(default)]
    pub requires_remote_admin: bool,
    #[serde(default)]
    pub order: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPanelSpecV1 {
    #[serde(default)]
    plugin: Option<serde::de::IgnoredAny>,
    panel_id: String,
    title: String,
    #[serde(default)]
    icon: Option<String>,
    slot: String,
    entry: String,
    #[serde(default)]
    scope: PanelScope,
    #[serde(default)]
    requires_services: Vec<PanelServiceRequirement>,
    #[serde(default)]
    requires_remote_admin: bool,
    #[serde(default)]
    order: i32,
}

impl<'de> Deserialize<'de> for PanelSpecV1 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPanelSpecV1::deserialize(deserializer)?;
        if raw.plugin.is_some() {
            return Err(serde::de::Error::custom(
                "panel declaration must not specify `plugin`; plugin identity is derived by the host",
            ));
        }
        let spec = Self {
            panel_id: raw.panel_id,
            title: raw.title,
            icon: raw.icon,
            slot: raw.slot,
            entry: raw.entry,
            scope: raw.scope,
            requires_services: raw.requires_services,
            requires_remote_admin: raw.requires_remote_admin,
            order: raw.order,
        };
        spec.normalize_and_validate().map_err(serde::de::Error::custom)
    }
}

impl PanelSpecV1 {
    /// Validates all v1 fields and returns a canonical normalized copy.
    pub fn normalize_and_validate(mut self) -> Result<Self, String> {
        if !is_short_identifier(&self.panel_id) {
            return Err(format!("invalid panel_id `{}`: expected [a-z][a-z0-9_-]{{0,63}}", self.panel_id));
        }
        let title_scalars = self.title.chars().count();
        if self.title.trim().is_empty() || title_scalars == 0 || title_scalars > 128 {
            return Err(format!("panel `{}` title must be 1..=128 non-blank Unicode scalars", self.panel_id));
        }
        if self.title.chars().any(char::is_control) {
            return Err(format!("panel `{}` title must not contain control characters", self.panel_id));
        }
        if let Some(icon) = &self.icon {
            validate_icon_key(icon)?;
        }
        if !is_short_identifier(&self.slot) {
            return Err(format!("panel `{}` has invalid slot `{}`", self.panel_id, self.slot));
        }
        self.entry = validate_normalized_html_entry(&self.entry)?;
        if self.requires_services.len() > MAX_SERVICES_PER_PANEL {
            return Err(format!(
                "panel `{}` exceeds maximum of {MAX_SERVICES_PER_PANEL} service requirements",
                self.panel_id
            ));
        }
        let mut normalized_services = Vec::with_capacity(self.requires_services.len());
        let mut seen_services = BTreeSet::new();
        for req in self.requires_services {
            let norm = req.normalize_and_validate()?;
            if !seen_services.insert(norm.service.clone()) {
                return Err(format!("panel `{}` declares duplicate service `{}`", self.panel_id, norm.service));
            }
            normalized_services.push(norm);
        }
        normalized_services.sort_by(|a, b| a.service.cmp(&b.service));
        self.requires_services = normalized_services;
        Ok(self)
    }
}

/// Validates and normalizes a list of panel specifications declared on a single manifest or Lua plugin.
pub fn validate_panel_list(panels: Vec<PanelSpecV1>) -> Result<Vec<PanelSpecV1>, String> {
    if panels.len() > MAX_PANELS_PER_PLUGIN {
        return Err(format!("panel list exceeds maximum of {MAX_PANELS_PER_PLUGIN} panels"));
    }
    let mut out = Vec::with_capacity(panels.len());
    let mut seen_ids = BTreeSet::new();
    for panel in panels {
        let norm = panel.normalize_and_validate()?;
        if !seen_ids.insert(norm.panel_id.clone()) {
            return Err(format!("duplicate panel_id `{}` in web.panels", norm.panel_id));
        }
        out.push(norm);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_panel() -> PanelSpecV1 {
        PanelSpecV1 {
            panel_id: "overview".into(),
            title: "Session Usage".into(),
            icon: Some("chart".into()),
            slot: "sidebar".into(),
            entry: "panels/overview.html".into(),
            scope: PanelScope::Session,
            requires_services: vec![PanelServiceRequirement {
                service: "usage".into(),
                methods: vec!["get".into()],
                optional_methods: vec![],
                capabilities: vec![],
            }],
            requires_remote_admin: false,
            order: 20,
        }
    }

    #[test]
    fn panel_spec_validation_accepts_valid_and_preserves_unknown_future_slots() {
        let mut p = sample_panel();
        p.slot = "future_drawer".into();
        let norm = p.normalize_and_validate().unwrap();
        assert_eq!(norm.slot, "future_drawer");
    }

    #[test]
    fn panel_spec_rejects_bad_entries_plugin_forgery_wildcards_and_duplicates() {
        for bad_entry in [
            "",
            "/panels/overview.html",
            "https://evil.example/a.html",
            "javascript:alert(1).html",
            "//host/a.html",
            "panels/a.html?x=1",
            "panels/a.html#frag",
            "panels\\a.html",
            "panels//a.html",
            "./panels/a.html",
            "panels/../a.html",
            "panels/%2e%2e/a.html",
            "panels/\x7f.html",
            "panels/\u{0085}.html",
            "panels/app.js",
        ] {
            let mut p = sample_panel();
            p.entry = bad_entry.into();
            assert!(p.normalize_and_validate().is_err(), "entry `{bad_entry}` must fail");
        }

        // Plugin forgery via JSON/TOML deserialization must fail.
        let forged = serde_json::json!({
            "plugin": "someone-else",
            "panel_id": "overview",
            "title": "Usage",
            "slot": "sidebar",
            "entry": "overview.html"
        });
        assert!(serde_json::from_value::<PanelSpecV1>(forged).is_err());

        // Wildcard service/method/capability rejected.
        let mut p = sample_panel();
        p.requires_services = vec![PanelServiceRequirement {
            service: "usage".into(),
            methods: vec!["*".into()],
            optional_methods: vec![],
            capabilities: vec![],
        }];
        assert!(p.normalize_and_validate().is_err());

        // Duplicate service rejected.
        let mut p = sample_panel();
        p.requires_services = vec![
            PanelServiceRequirement {
                service: "usage".into(),
                methods: vec!["get".into()],
                optional_methods: vec![],
                capabilities: vec![],
            },
            PanelServiceRequirement {
                service: "usage".into(),
                methods: vec![],
                optional_methods: vec![],
                capabilities: vec![],
            },
        ];
        assert!(p.normalize_and_validate().is_err());

        // Duplicate method rejected.
        let mut p = sample_panel();
        p.requires_services = vec![PanelServiceRequirement {
            service: "usage".into(),
            methods: vec!["get".into(), "get".into()],
            optional_methods: vec![],
            capabilities: vec![],
        }];
        assert!(p.normalize_and_validate().is_err());

        // Overlapping mandatory + optional method rejected; distinct optional_methods normalize cleanly.
        let mut p = sample_panel();
        p.requires_services = vec![PanelServiceRequirement {
            service: "schedule".into(),
            methods: vec!["snapshot".into()],
            optional_methods: vec!["snapshot".into()],
            capabilities: vec![],
        }];
        assert!(p.normalize_and_validate().is_err());
        let mut p_ok = sample_panel();
        p_ok.requires_services = vec![PanelServiceRequirement {
            service: "schedule".into(),
            methods: vec!["snapshot".into()],
            optional_methods: vec!["view".into(), "control".into()],
            capabilities: vec![],
        }];
        let norm_ok = p_ok.normalize_and_validate().unwrap();
        assert_eq!(norm_ok.requires_services[0].optional_methods, vec!["control", "view"]);

        // Title scalar bounds: 128 OK, 129 rejected.
        let mut p = sample_panel();
        p.title = "あ".repeat(128);
        assert!(p.clone().normalize_and_validate().is_ok());
        p.title = "あ".repeat(129);
        assert!(p.normalize_and_validate().is_err());
    }
}
