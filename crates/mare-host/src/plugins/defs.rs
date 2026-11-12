//! The plugin definitions a configuration asks for.

use mare_kernel::Kernel;
use mare_plugin::loader;

/// The plugin definitions this config asks for: every discovered source, minus plugins turned
/// off (`mare.plugin(name, { enabled = false })`) and builtins left out by `mare.builtins`
/// (SPEC §3.5.1). Load errors go to `on_error` with the services of the same-name definition the
/// unreadable one would have replaced (read this time, a left-out built-in included).
///
/// A plugin holding the slot (the name) of a built-in that is left out takes over that
/// built-in's services ([`mare_kernel::PluginDef::replaced_provide`]), as an `override = true`
/// replacement does (SPEC §3.3 rule ②): if it fails, the essential services the slot provided
/// fail with it, so a broken replacement of `permissions` blocks instead of silently running
/// without a policy. A left-out built-in with no slot-holder is a deliberate disable and only
/// that (dsh: a disabled entry is ignored).
pub(crate) fn wanted_defs(
    kernel: &Kernel,
    config: &serde_json::Value,
    cwd: &std::path::Path,
    trusted: bool,
    no_user: bool,
    on_error: &mut dyn FnMut(&mare_kernel::PluginSource, String, &[String]),
) -> Vec<mare_kernel::PluginDef> {
    let mut defs = Vec::new();
    let mut errors = Vec::new();
    for s in loader::discover(config, cwd, trusted, no_user) {
        match kernel.load_def(&s) {
            Ok(d) => defs.push(d),
            Err(e) => errors.push((s, e.to_string())),
        }
    }
    for (s, e) in errors {
        let slot = defs.iter().find(|d| d.name == s.name_hint).map(|d| d.services()).unwrap_or_default();
        on_error(&s, e, &slot);
    }
    // what each one declares (`tags`, `wires`) stays known while it is turned off
    kernel.set_declared(defs.iter().map(mare_kernel::PluginDef::declared).collect());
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
    let (kept, left_out): (Vec<_>, Vec<_>) = defs.into_iter().partition(|d| {
        d.source.origin != mare_kernel::Origin::Builtin || loader::builtin_enabled(&d.name, &d.tags, config)
    });
    let mut defs = kept;
    for b in left_out {
        if let Some(holder) = defs.iter_mut().find(|d| d.name == b.name) {
            holder.replaced_provide.extend(b.services().into_iter().filter(|s| !holder.provide.contains(s)));
        }
    }
    defs
}
