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
    dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()).to_string_lossy().into_owned()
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

/// Project resources that only load in a trusted project (SPEC §3.3, after pi
/// `coding-agent/docs/security.md`): `.mare/plugins`, `.mare/init.lua`, project hooks (part of
/// `.mare/init.lua`), `.mare/skills`, `.mare/prompts`, `.mare/SYSTEM.md`, `.mare/APPEND_SYSTEM.md`,
/// and `.agents/skills` in the cwd or an ancestor. A bare `.mare/` needs no decision.
pub fn protected_resources(cwd: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    let m = cwd.join(".mare");
    for name in ["plugins", "init.lua", "skills", "prompts", "SYSTEM.md", "APPEND_SYSTEM.md"] {
        let p = m.join(name);
        if p.exists() {
            out.push(p);
        }
    }
    let mut d = Some(cwd);
    while let Some(dir) = d {
        let p = dir.join(".agents").join("skills");
        if p.is_dir() {
            out.push(p);
        }
        d = dir.parent();
    }
    out
}

/// Where a trust decision came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `--approve` / `--no-approve`
    Cli,
    /// the nearest saved decision (this directory or a parent)
    Saved,
    /// asked now (interactive) and saved
    Asked,
    /// protected resources exist but nobody could be asked (headless, no terminal): untrusted
    Undecided,
    /// no protected resources and nothing saved: no decision needed
    NotNeeded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trust {
    pub trusted: bool,
    pub source: Source,
}

impl Trust {
    /// "trusted" | "untrusted" | "undecided" | "none" (exposed to Lua as `mare.args.trust`).
    /// "undecided" = protected resources skipped because nobody could be asked (counts as
    /// untrusted); "none" = nothing protected here and nothing saved.
    pub fn state(&self) -> &'static str {
        match (self.trusted, self.source) {
            (true, _) => "trusted",
            (false, Source::Undecided) => "undecided",
            (false, Source::NotNeeded) => "none",
            (false, _) => "untrusted",
        }
    }
}

/// Resolve trust for `cwd` (pi security.md order): a command-line `--approve` / `--no-approve`
/// first; otherwise, when protected resources exist, the nearest saved decision; otherwise the
/// global default, which is to ask (interactive terminals only — elsewhere nothing protected
/// loads). Plugins can't take part: they load only after this decision.
pub fn resolve_with(cwd: &Path, interactive: bool, cli: Option<bool>) -> Trust {
    if let Some(t) = cli {
        return Trust { trusted: t, source: Source::Cli };
    }
    if let Some(d) = decision(cwd) {
        return Trust { trusted: d, source: Source::Saved };
    }
    let protected = protected_resources(cwd);
    if protected.is_empty() {
        return Trust { trusted: false, source: Source::NotNeeded };
    }
    if !interactive || !std::io::stdin().is_terminal() {
        return Trust { trusted: false, source: Source::Undecided };
    }
    let names: Vec<String> = protected.iter().map(|p| p.strip_prefix(cwd).unwrap_or(p).display().to_string()).collect();
    eprint!(
        "\x1b[1m{}\x1b[0m contains project resources ({}).\nTrust this folder and load them? [y/N] ",
        cwd.display(),
        names.join(", ")
    );
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let yes = matches!(line.trim().to_lowercase().as_str(), "y" | "yes");
    let _ = set(cwd, yes);
    Trust { trusted: yes, source: Source::Asked }
}

/// [`resolve_with`] without a command-line override; just the answer.
pub fn resolve(cwd: &Path, interactive: bool) -> bool {
    resolve_with(cwd, interactive, None).trusted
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
        // a command-line override beats the saved decision
        assert_eq!(resolve_with(&child, false, Some(true)).source, Source::Cli);
        assert!(resolve_with(&child, false, Some(true)).trusted);
        assert_eq!(resolve_with(&child, false, None), Trust { trusted: false, source: Source::Saved });
        // nothing saved and nobody to ask: undecided, nothing protected loads
        let other = root.path().join("other");
        std::fs::create_dir_all(other.join(".mare")).unwrap();
        assert!(protected_resources(&other).is_empty(), "a bare .mare/ needs no decision");
        std::fs::create_dir_all(other.join(".mare/prompts")).unwrap();
        std::fs::create_dir_all(other.join("sub")).unwrap();
        std::fs::create_dir_all(other.join(".agents/skills")).unwrap();
        let found = protected_resources(&other.join("sub"));
        assert!(found.iter().any(|p| p.ends_with(".agents/skills")), "ancestor .agents/skills count");
        assert_eq!(protected_resources(&other).len(), 2);
        let t = resolve_with(&other, false, None);
        assert_eq!((t.trusted, t.state()), (false, "undecided"), "protected resources, nobody to ask");
        let plain = root.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(resolve_with(&plain, false, None).state(), "none", "nothing protected, nothing saved");
    }
}
