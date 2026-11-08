//! Project trust: a project's `.mare/plugins` (and `.mare/init.lua`) only load after the
//! user trusted the directory once. Decisions live in `~/.local/state/mare/trust.json`.

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::Result;

fn load() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(mare_shared::paths::trust_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save(t: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let p = mare_shared::paths::trust_file();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, serde_json::to_string_pretty(t)? + "\n")?;
    Ok(())
}

fn key(cwd: &Path) -> String {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()).to_string_lossy().into_owned()
}

/// Recorded decision for a directory (or its nearest recorded ancestor).
pub fn decision(cwd: &Path) -> Option<bool> {
    let t = load();
    let k = key(cwd);
    let mut p = Some(Path::new(&k));
    while let Some(d) = p {
        if let Some(v) = t.get(&*d.to_string_lossy()).and_then(|v| v.as_bool()) {
            return Some(v);
        }
        p = d.parent();
    }
    None
}

pub fn set(cwd: &Path, trusted: bool) -> Result<()> {
    let mut t = load();
    t.insert(key(cwd), serde_json::Value::Bool(trusted));
    save(&t)
}

/// Resolve trust for `cwd`. Only asks when the project actually has `.mare/` content and we
/// are attached to a terminal; otherwise untrusted projects simply don't load project plugins.
pub fn resolve(cwd: &Path, interactive: bool) -> bool {
    if !cwd.join(".mare").exists() {
        return false;
    }
    if let Some(d) = decision(cwd) {
        return d;
    }
    if !interactive || !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!(
        "\x1b[1m{}\x1b[0m contains project plugins/config (.mare/).\nTrust this folder and load them? [y/N] ",
        cwd.display()
    );
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let yes = matches!(line.trim().to_lowercase().as_str(), "y" | "yes");
    let _ = set(cwd, yes);
    yes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_inherit_and_override() {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: the only test in this binary that touches MARE_HOME
        unsafe { std::env::set_var("MARE_HOME", home.path()) };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("work");
        let child = parent.join("proj");
        std::fs::create_dir_all(&child).unwrap();
        assert_eq!(decision(&child), None);
        set(&parent, true).unwrap();
        assert_eq!(decision(&child), Some(true), "trust is inherited from the nearest recorded ancestor");
        set(&child, false).unwrap();
        assert_eq!(decision(&child), Some(false), "a closer decision wins");
        assert_eq!(decision(&parent), Some(true));
        // projects without .mare/ never load project plugins, trusted or not
        assert!(!resolve(&child, false));
    }
}
