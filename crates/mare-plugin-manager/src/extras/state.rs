//! `~/.config/mare/plugins.json`: reading and writing.

use crate::lock::{parse_versioned_json_object, write_json_atomic};
use crate::*;

/// `~/.config/mare/plugins.json` (LazyVim `lazyvim.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtrasFile {
    pub version: u32,
    #[serde(default)]
    pub plugins: Vec<PluginSelection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginSelection {
    pub source: String,
    pub name: String,
}

impl Default for ExtrasFile {
    fn default() -> Self {
        Self { version: EXTRAS_VERSION, plugins: vec![] }
    }
}

pub fn extras_path(cfg: &serde_json::Value) -> PathBuf {
    cfg.get(crate::lock::PROJECT_SCOPE_KEY)
        .and_then(serde_json::Value::as_str)
        .map(|dir| PathBuf::from(dir).join("plugins.json"))
        .unwrap_or_else(|| mare_shared::paths::config_dir().join("plugins.json"))
}

/// plugins.json; any format version other than [`EXTRAS_VERSION`] is refused (never rewritten).
pub(super) fn read_extras_at(p: &Path) -> Result<ExtrasFile> {
    match std::fs::read_to_string(p) {
        Ok(s) => {
            let raw: serde_json::Value =
                parse_versioned_json_object(&s, p).with_context(|| format!("{} is not valid", p.display()))?;
            let version = raw["version"].as_u64().unwrap_or(u64::MAX);
            if version > u64::from(EXTRAS_VERSION) {
                bail!(
                    "{} has version {} (this mare knows {EXTRAS_VERSION}): written by a newer mare — update mare",
                    p.display(),
                    version
                );
            }
            if version != u64::from(EXTRAS_VERSION) {
                bail!("{} has unsupported version {} (this mare knows {EXTRAS_VERSION})", p.display(), version);
            }
            serde_json::from_value(raw).with_context(|| format!("{} is not valid", p.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ExtrasFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Read user selections plus this trusted project's selections, without merging their files.
pub fn read_extras(cfg: &serde_json::Value) -> Result<ExtrasFile> {
    let user_path = extras_path(&serde_json::json!({}));
    let mut user = read_extras_at(&user_path)?;
    let scoped_path = extras_path(cfg);
    if scoped_path != user_path {
        for selection in read_extras_at(&scoped_path)?.plugins {
            if let Some(existing) = user.plugins.iter_mut().find(|item| item.name == selection.name) {
                *existing = selection;
            } else {
                user.plugins.push(selection);
            }
        }
    }
    Ok(user)
}

/// Saved sorted and without duplicates (LazyVim sorts `lazyvim.json`).
pub(super) fn write_extras(path: &Path, f: &ExtrasFile) -> Result<()> {
    let mut f = f.clone();
    f.version = EXTRAS_VERSION;
    f.plugins.sort_by(|a, b| (&a.name, &a.source).cmp(&(&b.name, &b.source)));
    f.plugins.dedup_by(|a, b| a.name == b.name);
    write_json_atomic(path, &f)
}
