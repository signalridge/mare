//! Plugin discovery. Load order (later overrides earlier on name clash):
//! builtin (embedded) → installed packages → `~/.config/mare/plugins` → trusted `.mare/plugins`.

use std::path::{Path, PathBuf};

use super::{Origin, PluginSource};

macro_rules! builtin {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/plugins/", $name, ".lua")))),*]
    };
}

/// Built-in plugins, embedded into the binary (Yazi `plugin_preset!` style). Debug builds read
/// them from `<repo>/plugins` instead so `/reload` picks up edits without rebuilding.
pub const BUILTINS: &[(&str, &str)] = builtin![
    "theme-default",
    "llm",
    "provider-openai",
    "provider-anthropic",
    "provider-openai-compat",
    "provider-google",
    "provider-faux",
    "session",
    "context",
    "tools",
    "tools-apply-patch",
    "agent",
    "commands",
    "ui",
    "usage",
    "statusline",
    "file-ref",
    "compact",
    "shell-mode",
    "notify",
];

pub fn builtin_sources() -> Vec<PluginSource> {
    // MARE_DEV_PLUGINS=<dir> loads builtins from disk in any build; debug builds default to the
    // source tree.
    let dev = std::env::var("MARE_DEV_PLUGINS").ok().map(PathBuf::from).or_else(|| {
        if cfg!(debug_assertions) { Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/plugins"))) } else { None }
    });
    BUILTINS
        .iter()
        .map(|(name, code)| {
            let path = dev.as_ref().map(|d| d.join(format!("{name}.lua"))).filter(|p| p.exists());
            PluginSource { name_hint: name.to_string(), origin: Origin::Builtin, path, code: Some(code) }
        })
        .collect()
}

/// Plugins in a directory: `name.lua` files or `name/init.lua` directories.
pub fn dir_sources(dir: &Path, origin: Origin, only: Option<&[String]>) -> Vec<PluginSource> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let name = if p.is_dir() {
            if !p.join("init.lua").exists() {
                continue;
            }
            p.file_name().and_then(|s| s.to_str()).map(str::to_string)
        } else {
            match p.extension().and_then(|s| s.to_str()) {
                Some("lua") => p.file_stem().and_then(|s| s.to_str()).map(str::to_string),
                _ => None,
            }
        };
        let Some(name) = name else { continue };
        if name.starts_with('_') || name.starts_with('.') {
            continue;
        }
        if let Some(only) = only
            && !only.iter().any(|o| o == &name)
        {
            continue;
        }
        out.push(PluginSource { name_hint: name, origin, path: Some(p), code: None });
    }
    out
}

/// Collect every plugin source in precedence order.
pub fn discover(cfg: &serde_json::Value, cwd: &Path, project_trusted: bool, no_user: bool) -> Vec<PluginSource> {
    let mut out = builtin_sources();
    if no_user {
        return out;
    }
    for pkg in crate::pkg::installed(cfg) {
        out.extend(dir_sources(&pkg.dir.join("plugins"), Origin::Package, pkg.only.as_deref()));
    }
    out.extend(dir_sources(&crate::paths::user_plugins_dir(), Origin::User, None));
    if project_trusted {
        out.extend(dir_sources(&cwd.join(".mare/plugins"), Origin::Project, None));
    }
    out
}
