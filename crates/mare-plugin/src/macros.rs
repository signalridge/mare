//! Crate-wide `macro_rules!` helpers for locating built-in preset sources and bytecode.

/// Just the names of built-in plugins (debug builds, which read sources live).
#[cfg_attr(not(debug_assertions), allow(unused_macros))]
macro_rules! plugin_names {
    ($($name:literal),* $(,)?) => {
        &[$($name),*]
    };
}

/// Directory of the preset in the source tree (used by debug builds to read live files).
#[cfg_attr(not(debug_assertions), allow(unused_macros))]
macro_rules! preset_dir {
    () => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/preset")
    };
}

/// `(name, bytecode)` for built-in plugins precompiled by `build.rs` into
/// `$OUT_DIR/bytecode/<name>.luac`.
#[cfg_attr(debug_assertions, allow(unused_macros))]
macro_rules! plugin_bytecode {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/", $name, ".luac")) as &[u8])),*]
    };
}
