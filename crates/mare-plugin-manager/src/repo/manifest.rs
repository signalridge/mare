//! `mare-plugin.toml`: a package's or catalog plugin's manifest.

use crate::*;

/// `mare-plugin.toml` at a package root or in a catalog plugin directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub name: Option<String>,
    pub description: Option<String>,
    /// required mare version, a semver range (`">=0.4"`)
    pub requires: Option<String>,
    pub version: Option<String>,
    pub provides: Option<PluginProvides>,
    #[serde(default)]
    pub platforms: Vec<PluginPlatform>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
    #[serde(default = "default_news")]
    pub news: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    // resource directories (custom overrides relative to package root)
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    // Catalog metadata and dependencies.
    pub category: Option<String>,
    #[serde(default)]
    pub deps: PluginDependencies,
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// Other catalog plugins this one needs.
    #[serde(default)]
    pub plugins: Vec<String>,
    pub recommended: Option<Recommended>,
    /// Declarative static frontend assets (`[web] dir = "dist"`).
    pub web: Option<WebManifest>,
}

fn default_news() -> String {
    "NEWS.md".into()
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PluginProvides {
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub mcp: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginPlatform {
    Linux,
    Macos,
    Windows,
}

impl PluginPlatform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }
}

/// A skipped plugin's manifest failure or unmet constraint.
#[derive(Debug, Clone, Serialize)]
pub struct ManifestDiagnostic {
    pub plugin: String,
    pub path: String,
    pub constraint: Option<String>,
    pub message: String,
}

/// `[web]` table in `mare-plugin.toml`: pre-built static assets served by the host webserver.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WebManifest {
    pub dir: String,
    pub prefix: Option<String>,
    pub index: Option<String>,
    pub fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_manifest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<mare_shared::web_panel::PanelSpecV1>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PluginDependencies {
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
}

/// Static project markers and programs used to recommend a catalog plugin.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recommended {
    #[serde(default)]
    pub root: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
}

pub fn manifest(dir: &Path) -> Result<Option<Manifest>> {
    let p = dir.join("mare-plugin.toml");
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            let document: toml::Value = toml::from_str(&s).with_context(|| format!("{} is not valid", p.display()))?;
            if document.get("extensions").is_some() {
                bail!("{}: extensions are no longer a supported resource kind", p.display());
            }
            let mut parsed: Manifest = document.try_into().with_context(|| format!("{} is not valid", p.display()))?;
            if let Some(web) = &mut parsed.web {
                if web.dir.trim().is_empty() {
                    bail!("{}: web.dir must be a non-empty string", p.display());
                }
                if let Some(bm) = &web.build_manifest {
                    mare_shared::web_panel::validate_normalized_relative_path(bm)
                        .map_err(|e| anyhow::anyhow!("{}: web.build_manifest: {e}", p.display()))?;
                }
                web.panels = mare_shared::web_panel::validate_panel_list(std::mem::take(&mut web.panels))
                    .map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
            }
            Ok(Some(parsed))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mare_shared::web_panel::PanelScope;

    #[test]
    fn toml_web_manifest_panels_parse_and_reject_invalid_specs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mare-plugin.toml"),
            r#"
name = "usage-ui"
[web]
dir = "dist"
build_manifest = "web-build.json"

[[web.panels]]
panel_id = "overview"
title = "Session Usage"
icon = "chart"
slot = "sidebar"
entry = "panels/overview.html"
scope = "session"
requires_services = [{ service = "usage", methods = ["list", "get"] }]
requires_remote_admin = false
order = 20
"#,
        )
        .unwrap();

        let m = manifest(dir.path()).unwrap().unwrap();
        let web = m.web.unwrap();
        assert_eq!(web.dir, "dist");
        assert_eq!(web.build_manifest.as_deref(), Some("web-build.json"));
        assert_eq!(web.panels.len(), 1);
        assert_eq!(web.panels[0].panel_id, "overview");
        assert_eq!(web.panels[0].scope, PanelScope::Session);
        assert_eq!(web.panels[0].requires_services[0].methods, vec!["get", "list"]);

        // Reject plugin forgery in [[web.panels]]
        std::fs::write(
            dir.path().join("mare-plugin.toml"),
            r#"
[web]
dir = "dist"
[[web.panels]]
plugin = "forged"
panel_id = "overview"
title = "Overview"
slot = "main"
entry = "index.html"
"#,
        )
        .unwrap();
        assert!(manifest(dir.path()).is_err());

        // Reject duplicate panel_id in [[web.panels]]
        std::fs::write(
            dir.path().join("mare-plugin.toml"),
            r#"
[web]
dir = "dist"
[[web.panels]]
panel_id = "overview"
title = "A"
slot = "main"
entry = "a.html"
[[web.panels]]
panel_id = "overview"
title = "B"
slot = "main"
entry = "b.html"
"#,
        )
        .unwrap();
        assert!(manifest(dir.path()).is_err());

        // Reject unknown fields in [web]
        std::fs::write(
            dir.path().join("mare-plugin.toml"),
            r#"
[web]
dir = "dist"
unexpected_key = true
"#,
        )
        .unwrap();
        assert!(manifest(dir.path()).is_err());
    }
}
