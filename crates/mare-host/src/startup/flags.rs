//! Pre-startup CLI extension flag discovery (`init.lua` `mare.flags.register` and plugin
//! `PluginDef.flags`), respecting `--no-plugins` and project trust without executing `apply()`.

use std::path::Path;

use anyhow::Result;

use crate::config::eval::evaluate_config;
use crate::plugins::defs::wanted_defs;
use mare_kernel::Kernel;
use mare_plugin::{self as lua, Env, Mode};
use mare_shared::flags::{FlagSpec, FlagStore};
use mare_shared::ui::UiShared;

fn has_extension_sources(cwd: &Path, trusted: bool) -> bool {
    let cfg_dir = mare_shared::paths::config_dir();
    mare_config::user_init().exists()
        || cfg_dir.join("plugins").exists()
        || mare_shared::paths::packages_dir().exists()
        || mare_pkg::extras_path().exists()
        || (trusted
            && mare_shared::project::resource_root(cwd)
                .root
                .is_some_and(|root| root.join(".mare/init.lua").exists() || root.join(".mare/plugins").exists()))
}

async fn discover_inner(cwd: &Path, trusted: bool, no_plugins: bool) -> Result<Vec<FlagSpec>> {
    let lua = lua::new_lua()?;
    let env = Env {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        ui: UiShared::new(),
        config: serde_json::Value::Object(Default::default()),
        args: serde_json::Value::Object(Default::default()),
    };
    let mare = lua::install(&lua, &env)?;
    mare.set("trusted", trusted)?;
    mare.set("no_user_plugins", no_plugins)?;
    let config = evaluate_config(&lua, &mare, cwd, trusted, &env.config, None).await?;
    let kernel = Kernel::new(lua, config.clone())?;
    let (defs, _) = wanted_defs(&kernel, &config, cwd, trusted, no_plugins, &mut |_, e, _| {
        tracing::debug!("cli flag discovery skipped plugin definition: {e}");
    });
    kernel.set_defs(defs);
    Ok(FlagStore::of(kernel.lua()).specs())
}

/// Discover extension CLI flags before `clap` parses command-line arguments.
///
/// Untrusted projects (neither saved as trusted nor passed `--approve`) never evaluate
/// `<root>/.mare/init.lua` or `<root>/.mare/plugins/`.
pub async fn discover_cli_flags(cwd: &Path, no_plugins: bool, cli_trust: Option<bool>) -> Vec<FlagSpec> {
    if no_plugins {
        return vec![];
    }
    let trusted = match cli_trust {
        Some(t) => t,
        None => mare_config::trust::decision(cwd).unwrap_or(false),
    };
    if !has_extension_sources(cwd, trusted) {
        return vec![];
    }
    match discover_inner(cwd, trusted, no_plugins).await {
        Ok(specs) => specs,
        Err(e) => {
            tracing::debug!("cli flag discovery failed: {e:#}");
            vec![]
        }
    }
}
