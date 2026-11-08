//! Plugin discovery. Load order (later overrides earlier on name clash):
//! builtin (embedded) → installed packages → `~/.config/mare/plugins` → trusted `.mare/plugins`.

use std::path::{Path, PathBuf};

use mare_kernel::{Origin, PluginSource};

/// Built-in plugins, embedded into the binary (Yazi `plugin_preset!` style). Debug builds read
/// them from `<repo>/plugins` instead so `/reload` picks up edits without rebuilding.
pub const BUILTINS: &[(&str, &str)] = mare_macro::plugin_preset![
    "theme-default",
    "llm",
    "provider-openai",
    "provider-anthropic",
    "provider-openai-compat",
    "provider-google",
    "session",
    "context",
    "tools",
    "tools-apply-patch",
    "jobs",
    "agent",
    "permissions",
    "commands",
    "review",
    "ui",
    "usage",
    "statusline",
    "file-ref",
    "compact",
    "shell-mode",
    "status",
    "notify",
    "profile",
    "user-config",
];

/// The same plugins precompiled to Lua 5.5 bytecode at build time (what mare actually loads).
pub const BUILTIN_BYTECODE: &[(&str, &[u8])] = mare_macro::plugin_bytecode![
    "theme-default",
    "llm",
    "provider-openai",
    "provider-anthropic",
    "provider-openai-compat",
    "provider-google",
    "session",
    "context",
    "tools",
    "tools-apply-patch",
    "jobs",
    "agent",
    "permissions",
    "commands",
    "review",
    "ui",
    "usage",
    "statusline",
    "file-ref",
    "compact",
    "shell-mode",
    "status",
    "notify",
    "profile",
    "user-config",
];

/// The scripted `faux` provider: tests, debug builds and `just bench` only (SPEC §3.5.1) —
/// release builds without the `faux` feature don't ship it.
#[cfg(any(debug_assertions, feature = "faux"))]
const FAUX: &[(&str, &[u8])] = mare_macro::plugin_bytecode!["provider-faux"];
#[cfg(not(any(debug_assertions, feature = "faux")))]
const FAUX: &[(&str, &[u8])] = &[];

/// Core builtins kept by `mare.builtins.profile = "minimal"` (plus the provider of the
/// configured model).
pub const MINIMAL: &[&str] =
    &["agent", "llm", "tools", "session", "context", "ui", "statusline", "commands", "theme-default"];

/// Which builtin plugins to load for this config: `mare.builtins.profile`, `.disable{}`,
/// `.enable{}` and `mare.plugin(name, { enabled = false })` (SPEC §3.5.1).
pub fn builtin_enabled(name: &str, cfg: &serde_json::Value) -> bool {
    let b = cfg.get("builtins");
    let list = |k: &str| -> Vec<String> {
        b.and_then(|b| b.get(k))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    if list("disabled").iter().any(|n| n == name) {
        return false;
    }
    if list("enabled").iter().any(|n| n == name) {
        return true;
    }
    if b.and_then(|b| b.get("profile")).and_then(|v| v.as_str()) == Some("minimal") {
        if MINIMAL.contains(&name) {
            return true;
        }
        // the provider of the configured model
        let prov = cfg.get("model").and_then(|m| m.as_str()).and_then(|m| m.split('/').next()).unwrap_or("openai");
        let want = match prov {
            "openai" => "provider-openai",
            "anthropic" => "provider-anthropic",
            "google" => "provider-google",
            "faux" => "provider-faux",
            _ => "provider-openai-compat",
        };
        return name == want;
    }
    true
}

pub fn builtin_sources() -> Vec<PluginSource> {
    // MARE_DEV_PLUGINS=<dir> loads builtins from disk in any build; debug builds default to the
    // source tree.
    let dev = std::env::var("MARE_DEV_PLUGINS").ok().map(PathBuf::from).or_else(|| {
        if cfg!(debug_assertions) { Some(PathBuf::from(concat!(mare_macro::preset_dir!(), "/plugins"))) } else { None }
    });
    BUILTIN_BYTECODE
        .iter()
        .chain(FAUX.iter())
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
    for pkg in mare_pkg::installed(cfg) {
        out.extend(dir_sources(&pkg.dir.join("plugins"), Origin::Package, pkg.only.as_deref()));
    }
    out.extend(dir_sources(&mare_shared::paths::user_plugins_dir(), Origin::User, None));
    if project_trusted {
        out.extend(dir_sources(&cwd.join(".mare/plugins"), Origin::Project, None));
    }
    out
}
