//! Lua runtime setup (Yazi `yazi-plugin` style): builds a VM with every `mare.*` primitive from
//! mare-binding, the UI prelude/components and config API from the preset, then freezes the
//! standard library. `preset/` holds the built-in Lua plugins, UI components and `types/`.

#[macro_use]
mod macros;

pub mod config_load;
mod config_origin;
mod contracts;
pub mod engines;
pub mod flags;
mod global;
mod hostname;
pub mod install;
pub mod llm_codec;
pub mod loader;
mod lua_cov;
pub mod pkg_binding;
mod preset_texts;
pub mod runtime;
#[cfg(not(debug_assertions))]
pub(crate) mod runtime_archive;
mod spec_runner;
mod test_host;
pub mod update;
mod vm;

#[cfg(test)]
mod mcp_login_ca_tests;
#[cfg(test)]
mod preset_tests;
#[cfg(test)]
mod tool_constraints_tests;

#[cfg(test)]
pub use contracts::service_contracts_chunk;
pub use contracts::{builtin_service_contracts, service_contracts_lua};
pub use engines::config::load_config_api;
pub use global::{Env, SUBAGENT_GLOBAL_NAME, WEBSERVER_GLOBAL_NAME, install};
pub use llm_codec::install_event_codecs;
pub use mare_shared::lua::isolated_env;
pub use mare_shared::ui::Mode;
pub use preset_texts::{
    NEWS_VERSION, i18n_lua, keymap_lua, news_text, read_builtin_resource, skill_texts, test_lua, types_texts,
    ui_components, ui_prelude, ui_shell,
};
pub(crate) use preset_texts::{
    decode_resource_bytes, i18n_chunk, keymap_chunk, ui_components_chunk, ui_prelude_chunk, ui_shell_chunk,
    validate_resource_path,
};
pub use spec_runner::{SpecFailure, SpecOptions, SpecReport, run_spec, run_spec_with_options};
pub use vm::{DEFAULT_LUA_MEMORY_MB, GC_MINOR_MULTIPLIER, flush_lua_cov, new_lua, set_memory_limit_mb};
