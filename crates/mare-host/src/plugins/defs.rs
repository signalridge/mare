//! The plugin definitions a configuration asks for.

use mare_kernel::Kernel;
use mare_plugin::loader;

/// The plugin definitions this config asks for: every discovered source, minus plugins turned
/// off (`mare.plugin(name, { enabled = false })`) and builtins left out by `mare.builtins`
/// (SPEC §3.5.1). Load errors go to `on_error`.
pub(crate) fn wanted_defs(
    kernel: &Kernel,
    config: &serde_json::Value,
    cwd: &std::path::Path,
    trusted: bool,
    no_user: bool,
    on_error: &mut dyn FnMut(&mare_kernel::PluginSource, String),
) -> Vec<mare_kernel::PluginDef> {
    let mut defs = Vec::new();
    for s in &loader::discover(config, cwd, trusted, no_user) {
        match kernel.load_def(s) {
            Ok(d) => defs.push(d),
            Err(e) => on_error(s, e.to_string()),
        }
    }
    let disabled: Vec<String> = config
        .get("plugins")
        .and_then(|p| p.as_object())
        .map(|t| {
            t.iter()
                .filter(|(_, v)| v.get("enabled").and_then(|e| e.as_bool()) == Some(false))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    defs.retain(|d| !disabled.contains(&d.name));
    defs.retain(|d| d.source.origin != mare_kernel::Origin::Builtin || loader::builtin_enabled(&d.name, config));
    defs
}
