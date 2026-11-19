//! `~/.config/mare/extras.json`: reading, version migration, writing, and the catalogs' renames.

use super::catalog::{catalog_dir_of, catalog_sources};
use crate::lock::{parse_versioned_json_object, write_json_atomic};
use crate::*;

/// `~/.config/mare/extras.json` (LazyVim `lazyvim.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtrasFile {
    pub version: u32,
    #[serde(default)]
    pub extras: Vec<String>,
}

impl Default for ExtrasFile {
    fn default() -> Self {
        Self { version: EXTRAS_VERSION, extras: vec![] }
    }
}

pub fn extras_path() -> PathBuf {
    mare_shared::paths::config_dir().join("extras.json")
}

/// extras.json; a newer format than this mare knows is refused (never rewritten), older ones
/// are migrated in memory and written back by the next change (LazyVim `lazyvim.json` version).
pub fn read_extras() -> Result<ExtrasFile> {
    let p = extras_path();
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            let f: ExtrasFile =
                parse_versioned_json_object(&s, &p).with_context(|| format!("{} is not valid", p.display()))?;
            if f.version > EXTRAS_VERSION {
                bail!(
                    "{} has version {} (this mare knows {EXTRAS_VERSION}): written by a newer mare — upgrade mare",
                    p.display(),
                    f.version
                );
            }
            Ok(migrate_extras_file(f))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ExtrasFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Bring an older extras.json to [`EXTRAS_VERSION`] (version 0 = no version field yet: same
/// shape).
fn migrate_extras_file(mut f: ExtrasFile) -> ExtrasFile {
    f.version = EXTRAS_VERSION;
    f
}

/// Saved sorted and without duplicates (LazyVim sorts `lazyvim.json`).
pub(super) fn write_extras(f: &ExtrasFile) -> Result<()> {
    let mut f = f.clone();
    f.version = EXTRAS_VERSION;
    f.extras.sort();
    f.extras.dedup();
    write_json_atomic(&extras_path(), &f)
}

/// The catalog's rename table (`extras.toml` at the repo root, LazyVim `renamed_extras` /
/// `deprecated_extras`).
#[derive(Debug, Default, Deserialize)]
struct Renames {
    #[serde(default)]
    renamed: BTreeMap<String, String>,
    #[serde(default)]
    deprecated: BTreeMap<String, String>,
}

/// At startup: apply the catalogs' renames to extras.json and drop deprecated extras, writing
/// it back when something changed. Returns notices.
pub fn migrate_extras() -> Vec<String> {
    migrate_extras_for(&serde_json::json!({}))
}

pub fn migrate_extras_for(cfg: &serde_json::Value) -> Vec<String> {
    let o = PkgOptions::from_config(cfg);
    let mut table = Renames::default();
    let mut notices = vec![];
    for repo in catalog_sources(&o) {
        let Ok(s) = std::fs::read_to_string(catalog_dir_of(&repo).join("extras.toml")) else { continue };
        match toml::from_str::<Renames>(&s) {
            Ok(t) => {
                table.renamed.extend(t.renamed);
                table.deprecated.extend(t.deprecated);
            }
            Err(_) => notices.push(format!("{repo}/extras.toml is not valid; extras.json left as is")),
        }
    }
    if table.renamed.is_empty() && table.deprecated.is_empty() {
        return notices;
    }
    let Ok(_guard) = crate::lock::extras_lock_guard() else { return notices };
    // an unreadable extras.json is reported by `problems`
    let Ok(mut f) = read_extras() else { return notices };
    let mut out: Vec<String> = vec![];
    for e in &f.extras {
        if let Some(new) = table.renamed.get(e) {
            notices.push(format!("extra {e} is now {new} (extras.json updated)"));
            if !out.contains(new) {
                out.push(new.clone());
            }
        } else if let Some(why) = table.deprecated.get(e) {
            notices.push(format!("extra {e} was removed: {why} (dropped from extras.json)"));
        } else if !out.contains(e) {
            out.push(e.clone());
        }
    }
    if out != f.extras {
        f.extras = out;
        if let Err(e) = write_extras(&f) {
            notices.push(format!("could not update extras.json: {e:#}"));
        }
    }
    notices
}
