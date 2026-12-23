//! `mare_lib.lua` outside a host: tests that load it as a standalone chunk first preload its
//! internal parts (`mare_lib/internal/*.lua`), which it requires at load time.

/// Register every `preset/plugins/lua/mare_lib/internal/<stem>.lua` as
/// `mare_lib.internal.<stem>` in `lua`'s `package.preload`.
pub fn preload_mare_lib_internals(lua: &mlua::Lua) {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../mare-plugin/preset/plugins/lua/mare_lib/internal");
    let preload: mlua::Table = lua.globals().get::<mlua::Table>("package").unwrap().get("preload").unwrap();
    let mut parts = 0;
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if path.extension() != Some("lua".as_ref()) {
            continue;
        }
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let chunk =
            lua.load(std::fs::read_to_string(&path).unwrap()).set_name(format!("@mare_lib/internal/{stem}.lua"));
        preload.set(format!("mare_lib.internal.{stem}"), chunk.into_function().unwrap()).unwrap();
        parts += 1;
    }
    assert!(parts > 0, "mare_lib/internal/*.lua not found");
}
