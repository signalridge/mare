use std::path::Path;

/// Walk every non-directory entry below `dir`, reporting directories for Cargo reruns.
pub fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            println!("cargo:rerun-if-changed={}", path.display());
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// `(module name, path relative to lua/)` for every `.lua` below `dir` (`a/b.lua` → `a.b`,
/// `a/init.lua` → `a`).
pub fn collect_modules(root: &Path, dir: &Path) -> Vec<(String, String)> {
    let mut paths = Vec::new();
    walk(dir, &mut paths);
    paths
        .into_iter()
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("lua"))
        .map(|path| {
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let module = rel.trim_end_matches(".lua").trim_end_matches("/init").replace('/', ".");
            (module, rel)
        })
        .collect()
}
