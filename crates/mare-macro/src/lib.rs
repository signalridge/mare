//! Embedding macros for the built-in plugin preset (Yazi `yazi-macro` `plugin_preset!` style).

/// Embed preset files of the calling crate: `preset!("plugins/agent.lua")` →
/// `include_str!("<crate>/preset/plugins/agent.lua")`. Release builds ship the embedded copy;
/// [`preset_live!`] lets debug builds read the file from disk instead.
#[macro_export]
macro_rules! preset {
    ($path:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/preset/", $path))
    };
}

/// A list of `(name, embedded source)` for `preset/plugins/<name>.lua`.
#[macro_export]
macro_rules! plugin_preset {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/preset/plugins/", $name, ".lua")))),*]
    };
}

/// Directory of the preset in the source tree (used by debug builds to read live files).
#[macro_export]
macro_rules! preset_dir {
    () => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/preset")
    };
}
