//! Which entries of a `plugins/` directory are plugins — the one rule the loader and the
//! manager's health checks share (lazy.nvim `lua/lazy/core/util.lua:310` `M.lsmod`).

use std::path::{Path, PathBuf};

/// One plugin in a directory: a `name.lua` file or a `name/init.lua` directory.
pub struct PluginEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Plugins in `dir`, sorted by path; `_`/`.`-prefixed names are skipped and `only` filters by name.
pub fn plugin_entries(dir: &Path, only: Option<&[String]>) -> Vec<PluginEntry> {
    let mut paths: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let is_dir = path.is_dir();
            let name = if is_dir && path.join("init.lua").exists() {
                path.file_name()
            } else if !is_dir && path.extension().and_then(|ext| ext.to_str()) == Some("lua") {
                path.file_stem()
            } else {
                None
            };
            let name = name?.to_str()?.to_string();
            if name.starts_with('_') || name.starts_with('.') || only.is_some_and(|only| !only.contains(&name)) {
                return None;
            }
            Some(PluginEntry { name, path, is_dir })
        })
        .collect()
}
