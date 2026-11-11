//! Plugins the user turned off (SPEC §3.3, §3.5.1): `mare.plugin(name, { enabled = false })`,
//! `mare.builtins.disable { name }`, or a built-in `mare.builtins.profile = "minimal"` leaves
//! out. `mare._plugin_disabled(name)` tells the llm plugin that a model's provider is missing
//! because its plugin is disabled — the session's model then stays selected and its prompts are
//! refused, as for a failed provider, instead of silently switching to another provider.

use std::sync::Arc;

use mlua::Table;

use mare_plugin::loader;

use crate::Host;

/// Whether plugin `name` is turned off by `config` (the same rule as the host's `wanted_defs`).
pub(crate) fn disabled(config: &serde_json::Value, name: &str) -> bool {
    let off = config.get("plugins").and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|e| e.as_bool())
        == Some(false);
    // provider-faux is a built-in too (tests, offline demos), outside BUILTIN_NAMES
    let builtin = loader::BUILTIN_NAMES.contains(&name) || name == "provider-faux";
    off || (builtin && !loader::builtin_enabled(name, config))
}

/// Register `mare._plugin_disabled(name) -> boolean`: turned off by the current config and not
/// running.
pub(crate) fn install(host: &Arc<Host>, mare: &Table) -> mlua::Result<()> {
    let weak = Arc::downgrade(host);
    let f = host.lua().create_function(move |_, name: String| {
        Ok(weak.upgrade().is_some_and(|h| !h.kernel.is_active(&name) && disabled(&h.kernel.config(), &name)))
    })?;
    mare.set("_plugin_disabled", f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_by_enabled_false_builtins_or_profile() {
        let cfg = json!({ "plugins": { "provider-x": { "enabled": false } } });
        assert!(disabled(&cfg, "provider-x"));
        assert!(!disabled(&cfg, "provider-y"));
        let cfg = json!({ "builtins": { "disabled": ["provider-anthropic"] } });
        assert!(disabled(&cfg, "provider-anthropic"));
        assert!(!disabled(&cfg, "provider-google"));
        let cfg = json!({ "model": "faux/echo", "builtins": { "profile": "minimal" } });
        assert!(disabled(&cfg, "provider-anthropic"), "left out by the profile");
        assert!(!disabled(&cfg, "provider-faux"), "the configured model's provider stays");
        assert!(!disabled(&cfg, "my-plugin"), "the profile only concerns built-ins");
    }
}
