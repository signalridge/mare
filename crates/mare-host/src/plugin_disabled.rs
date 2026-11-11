//! Plugins the user turned off (SPEC §3.3, §3.5.1): `mare.plugin(name, { enabled = false })` or
//! `mare.builtins.disable { name }` — explicit choices only: the minimal profile keeps every
//! built-in provider. `mare._plugin_disabled(name)` tells the llm plugin that a model's provider
//! is missing because its plugin is disabled — the session's model then stays selected and its
//! prompts are refused, as for a failed provider, instead of silently switching to another one.

use std::sync::Arc;

use mlua::Table;

use crate::Host;

/// Whether the user turned plugin `name` off in `config` (`enabled = false`, `builtins.disable`).
pub(crate) fn disabled(config: &serde_json::Value, name: &str) -> bool {
    let off = config.get("plugins").and_then(|p| p.get(name)).and_then(|p| p.get("enabled")).and_then(|e| e.as_bool())
        == Some(false);
    let listed = config
        .get("builtins")
        .and_then(|b| b.get("disabled"))
        .and_then(|d| d.as_array())
        .is_some_and(|d| d.iter().any(|n| n.as_str() == Some(name)));
    off || listed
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
    fn only_an_explicit_disable_counts() {
        let cfg = json!({ "plugins": { "provider-x": { "enabled": false } } });
        assert!(disabled(&cfg, "provider-x"));
        assert!(!disabled(&cfg, "provider-y"));
        let cfg = json!({ "builtins": { "disabled": ["provider-anthropic"] } });
        assert!(disabled(&cfg, "provider-anthropic"));
        assert!(!disabled(&cfg, "provider-google"));
        let cfg = json!({ "model": "faux/echo", "builtins": { "profile": "minimal" } });
        assert!(!disabled(&cfg, "provider-anthropic"), "the minimal profile keeps every provider");
    }
}
