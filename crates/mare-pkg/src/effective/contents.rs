//! Package contents besides `plugins/` (SPEC §3.3 part two): skills, prompts, themes, types.

use crate::repo::hash::walk_files;
use crate::*;

/// What a package may ship besides `plugins/`: `skills/`, `prompts/`, `themes/` and `types/`
/// (LuaLS definitions).
pub const CONTENT_KINDS: &[&str] = &["skills", "prompts", "themes", "types"];

/// `(package, <root>/<kind>)` of the installed, loadable packages that have that directory, in
/// load order. `only` narrows a package's plugins, not its other contents.
pub fn content_dirs(cfg: &serde_json::Value, kind: &str) -> Vec<(String, PathBuf)> {
    if !CONTENT_KINDS.contains(&kind) {
        return vec![];
    }
    installed(cfg)
        .into_iter()
        .filter_map(|p| {
            let d = p.dir.join(kind);
            d.is_dir().then_some((p.name, d))
        })
        .collect()
}

/// Where the packages' `types/` are mirrored for LuaLS (`.luarc.json` `workspace.library` lists
/// it next to the runtime types): one directory per package.
pub fn types_dir() -> PathBuf {
    mare_shared::paths::data_dir().join("package-types")
}

/// Mirror every installed package's `types/*.lua` into [`types_dir`]; files already identical
/// are left alone and those of packages no longer installed are removed.
pub fn refresh_types(cfg: &serde_json::Value) -> Result<()> {
    let root = types_dir();
    let mut want: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for (name, dir) in content_dirs(cfg, "types") {
        let seg: String =
            name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
        for (rel, f) in walk_files(&dir) {
            if rel.ends_with(".lua") && f.is_file() {
                want.insert(root.join(&seg).join(&rel), std::fs::read(&f)?);
            }
        }
    }
    if want.is_empty() && !root.exists() {
        return Ok(());
    }
    for (_, f) in walk_files(&root) {
        if !want.contains_key(&f) {
            let _ = std::fs::remove_file(&f);
            let mut p = f.parent().map(Path::to_path_buf);
            while let Some(d) = p.filter(|d| *d != root && std::fs::remove_dir(d).is_ok()) {
                p = d.parent().map(Path::to_path_buf);
            }
        }
    }
    for (p, bytes) in want {
        if std::fs::read(&p).ok().as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, bytes).with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(())
}
