//! `mare-pkg.toml`: a package's (or an extra's) manifest.

use crate::*;

/// `mare-pkg.toml` at a package root, or in an extra's plugin directory.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub name: Option<String>,
    pub description: Option<String>,
    /// required mare version, a semver range (`">=0.4"`)
    pub requires: Option<String>,
    pub version: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    // resource directories (custom overrides relative to package root)
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    // extras (SPEC §3.3 part 3.5)
    pub category: Option<String>,
    #[serde(default)]
    pub packages: ExtraPackages,
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// other extras this one needs (enabled with it; the panel shows "needed by")
    #[serde(default)]
    pub extras: Vec<String>,
    pub recommended: Option<Recommended>,
    /// Declarative static frontend assets (`[web] dir = "dist"`, WEB3, SPEC §5.13).
    pub web: Option<WebManifest>,
}

/// `[web]` table in `mare-pkg.toml`: pre-built static assets served by the host webserver (WEB3).
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebManifest {
    pub dir: String,
    pub prefix: Option<String>,
    pub index: Option<String>,
    pub fallback: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ExtraPackages {
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
}

/// `recommended = { root = [...], cmd = [...] }` (LazyVim `wants({ft, root})`; `cmd` = a program
/// on PATH), or `lua = "recommend.lua"`: a file returning a function evaluated by the pkg plugin.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Recommended {
    #[serde(default)]
    pub root: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    pub lua: Option<String>,
}

pub fn manifest(dir: &Path) -> Result<Option<Manifest>> {
    let p = dir.join("mare-pkg.toml");
    match std::fs::read_to_string(&p) {
        Ok(s) => Ok(Some(toml::from_str(&s).with_context(|| format!("{} is not valid", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}
