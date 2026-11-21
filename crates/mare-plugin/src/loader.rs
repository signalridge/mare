//! Plugin discovery. Load order (precedence order):
//! builtin (embedded) → installed packages → `~/.config/mare/plugins` → trusted `.mare/plugins`.
//! On a name clash a later source replaces an earlier one only if its definition says
//! `override = true`; otherwise it is refused (SPEC §3.5.1, mare-kernel `OverrideRefusal`).
//! A package's other directories (SPEC §3.3 part two) are picked up by the plugins that own
//! them through `mare.pkg.dirs(kind)`: `skills/` and `prompts/` by context, `themes/` by
//! theme-default; `types/` is mirrored for LuaLS ([`mare_pkg::refresh_types`]).

use std::path::{Path, PathBuf};

use mare_kernel::{Origin, PluginSource};

/// The built-in plugins, listed once. Release builds embed their sources and precompiled
/// bytecode (Yazi `plugin_preset!` style); debug builds read `preset/plugins/*.lua` live, so
/// editing one never recompiles anything — `/reload` picks it up.
macro_rules! builtins {
    ($($m:ident)::+) => {
        $($m)::+![
            "keymap-default",
            "theme-default",
            "llm",
            "provider-openai",
            "provider-anthropic",
            "provider-openai-compat",
            "provider-google",
            "provider-opencode-go",
            "session",
            "conversations",
            "query",
            "query-disk",
            "context",
            "tools",
            "sandbox",
            "tools-apply-patch",
            "proc",
            "terminal",
            "jobs",
            "fs",
            "web",
            "webserver",
            "web-fetch-http",
            "mcp",
            "agent",
            "message",
            "repeat-guard",
            "permissions",
            "approvals",
            "approval-review-model",
            "agent-approvals",
            "commands",
            "review",
            "changes",
            "pkg",
            "lua-console",
            "ui",
            "images",
            "copy",
            "usage",
            "baseline",
            "statusline",
            "file-ref",
            "compact",
            "shell-mode",
            "status",
            "agents",
            "subagent",
            "notify",
            "profile",
            "update-check",
            "onboarding",
            "spill",
            "user-config",
        ]
    };
}

/// Names of the built-in plugins (load order).
pub const BUILTIN_NAMES: &[&str] = builtins!(mare_macro::plugin_names);

/// Embedded sources (release builds; extracted to the runtime dir for reading and copying).
#[cfg(not(debug_assertions))]
pub const BUILTINS: &[(&str, &str)] = builtins!(mare_macro::plugin_preset);

/// The same plugins precompiled to Lua 5.5 bytecode at build time (what release mare loads).
#[cfg(not(debug_assertions))]
pub const BUILTIN_BYTECODE: &[(&str, &[u8])] = builtins!(mare_macro::plugin_bytecode);

/// Implementation modules of the two-layer built-ins (`preset/plugins/lua/<plugin>/<mod>.lua`,
/// SPEC §3.2.1): (module name, source, bytecode). Debug builds `require` them from the source
/// tree instead (the kernel's module searcher).
#[cfg(not(debug_assertions))]
pub const BUILTIN_MODULES: &[(&str, &str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/builtin_modules.rs"));

#[cfg(not(debug_assertions))]
fn module_bytecode() -> &'static [(&'static str, &'static [u8])] {
    static M: std::sync::OnceLock<Vec<(&'static str, &'static [u8])>> = std::sync::OnceLock::new();
    M.get_or_init(|| BUILTIN_MODULES.iter().map(|(n, _, b)| (*n, *b)).collect())
}

/// The scripted `faux` provider: tests, debug builds and `just bench` only (SPEC §3.5.1) —
/// release builds without the `faux` feature don't ship it.
#[cfg(all(not(debug_assertions), feature = "faux"))]
const FAUX: &[(&str, &[u8])] = mare_macro::plugin_bytecode!["provider-faux"];
#[cfg(all(not(debug_assertions), not(feature = "faux")))]
const FAUX: &[(&str, &[u8])] = &[];

/// Source of a built-in plugin as text (runtime-dir extraction).
pub fn builtin_text(name: &str) -> Option<std::borrow::Cow<'static, str>> {
    #[cfg(debug_assertions)]
    {
        std::fs::read_to_string(Path::new(mare_macro::preset_dir!()).join("plugins").join(format!("{name}.lua")))
            .ok()
            .map(std::borrow::Cow::Owned)
    }
    #[cfg(not(debug_assertions))]
    {
        BUILTINS.iter().find(|(n, _)| *n == name).map(|(_, c)| std::borrow::Cow::Borrowed(*c))
    }
}

/// Every built-in implementation module as (path relative to `plugins/lua/`, source): the
/// runtime directory mirrors them next to the plugins, so a copied built-in (or
/// `MARE_DEV_PLUGINS` pointed at those files) still finds its `lua/` modules.
pub fn builtin_module_texts() -> Vec<(String, std::borrow::Cow<'static, str>)> {
    #[cfg(debug_assertions)]
    {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, std::borrow::Cow<'static, str>)>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else if p.extension().and_then(|s| s.to_str()) == Some("lua")
                    && let Ok(text) = std::fs::read_to_string(&p)
                {
                    let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                    out.push((rel, std::borrow::Cow::Owned(text)));
                }
            }
        }
        let root = Path::new(mare_macro::preset_dir!()).join("plugins").join("lua");
        let mut out = vec![];
        walk(&root, &root, &mut out);
        out
    }
    #[cfg(not(debug_assertions))]
    {
        BUILTIN_MODULES
            .iter()
            .map(|(n, src, _)| (format!("{}.lua", n.replace('.', "/")), std::borrow::Cow::Borrowed(*src)))
            .collect()
    }
}

/// The plugin-set presets the host provides (`plugins.preset`, SPEC §5.8.2 第 3 条).
pub const PLUGIN_PRESETS: &[&str] = &["minimal"];

/// The known `plugins.preset` of `cfg`, or None (unset, or an unknown name: a configuration error
/// reported by the config layer, then treated as no preset).
pub fn plugin_preset(cfg: &serde_json::Value) -> Option<&'static str> {
    let name = cfg.get("plugins")?.get("preset")?.as_str()?;
    PLUGIN_PRESETS.iter().find(|p| **p == name).copied()
}

/// The effective `plugins.<name>.enabled` of a name slot (SPEC §3.5.1 名字槽位, §5.8.2 第 3 条):
/// a value set in any layer wins; otherwise `plugins.preset = "minimal"` gives `false` to a slot
/// whose effective definition is a built-in (`builtin`) tagged neither `minimal` nor `provider`.
/// A provider is never decided by the preset: a session or `/model` may pick any of them (Codex
/// merges every built-in provider whatever the profile, `core/src/config/mod.rs:3655-3656`).
pub fn slot_enabled(name: &str, builtin: bool, tags: &[String], cfg: &serde_json::Value) -> bool {
    let explicit =
        cfg.get("plugins").and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|e| e.as_bool());
    if let Some(enabled) = explicit {
        return enabled;
    }
    match plugin_preset(cfg) {
        Some("minimal") if builtin => tags.iter().any(|t| t == "minimal" || t == "provider"),
        _ => true,
    }
}

pub fn builtin_sources() -> Vec<PluginSource> {
    // debug builds: the live source tree (no embedded copy exists)
    #[cfg(debug_assertions)]
    {
        let dir = std::env::var("MARE_DEV_PLUGINS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(concat!(mare_macro::preset_dir!(), "/plugins")));
        BUILTIN_NAMES
            .iter()
            .chain(std::iter::once(&"provider-faux"))
            .map(|name| PluginSource {
                name_hint: name.to_string(),
                origin: Origin::Builtin,
                path: Some(dir.join(format!("{name}.lua"))),
                code: None,
            })
            .collect()
    }
    // release builds: embedded bytecode; MARE_DEV_PLUGINS=<dir> overrides with files on disk
    #[cfg(not(debug_assertions))]
    {
        mare_kernel::set_builtin_modules(module_bytecode());
        let dev = std::env::var("MARE_DEV_PLUGINS").ok().map(PathBuf::from);
        BUILTIN_BYTECODE
            .iter()
            .chain(FAUX.iter())
            .map(|(name, code)| {
                let path = dev.as_ref().map(|d| d.join(format!("{name}.lua"))).filter(|p| p.exists());
                PluginSource { name_hint: name.to_string(), origin: Origin::Builtin, path, code: Some(code) }
            })
            .collect()
    }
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
/// The plugins the installed, enabled packages of `cfg` ship (`<package>/plugins`, `only` applied).
pub fn package_sources(cfg: &serde_json::Value) -> Vec<PluginSource> {
    mare_pkg::installed(cfg)
        .into_iter()
        .flat_map(|pkg| dir_sources(&pkg.dir.join("plugins"), Origin::Package, pkg.only.as_deref()))
        .collect()
}

pub fn discover(cfg: &serde_json::Value, cwd: &Path, project_trusted: bool, no_user: bool) -> Vec<PluginSource> {
    let mut out = builtin_sources();
    if no_user {
        return out;
    }
    out.extend(package_sources(cfg));
    out.extend(dir_sources(&mare_shared::paths::user_plugins_dir(), Origin::User, None));
    if project_trusted && let Some(mare_dir) = mare_shared::project::resource_root(cwd).mare_dir() {
        out.extend(dir_sources(&mare_dir.join("plugins"), Origin::Project, None));
    }
    out
}
