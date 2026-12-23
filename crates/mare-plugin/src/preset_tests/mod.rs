//! Behaviour tests for built-in preset Lua plugins, run against their sources in a bare VM.

mod cold_submodules;
mod mare_lib;
mod news;
mod plugins_watch;
mod profile;
mod review;

/// A plain VM with `mare_lib`'s internal parts (`mare_lib/internal/*.lua`, which it requires
/// at load time) in `package.preload`, and the `mare_lib.lua` source to load as a chunk.
fn mare_lib_vm() -> (mlua::Lua, String) {
    let lua = mlua::Lua::new();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua");
    let preload: mlua::Table = lua.globals().get::<mlua::Table>("package").unwrap().get("preload").unwrap();
    for path in std::fs::read_dir(dir.join("mare_lib/internal")).into_iter().flatten().flatten().map(|e| e.path()) {
        if path.extension() != Some("lua".as_ref()) {
            continue;
        }
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let chunk =
            lua.load(std::fs::read_to_string(&path).unwrap()).set_name(format!("@mare_lib/internal/{stem}.lua"));
        preload.set(format!("mare_lib.internal.{stem}"), chunk.into_function().unwrap()).unwrap();
    }
    assert!(preload.pairs::<mlua::Value, mlua::Value>().count() > 0, "mare_lib/internal/*.lua not found");
    (lua, std::fs::read_to_string(dir.join("mare_lib.lua")).unwrap())
}
