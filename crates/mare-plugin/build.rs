//! Precompile the built-in Lua plugins to bytecode with the same vendored Lua 5.5 the binary
//! uses (SPEC §3.2.1). The bytecode keeps debug info (line numbers in errors).

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // debug builds read the preset live from the source tree (no embedded copy): don't compile
    // bytecode and don't watch the Lua files, so editing them never triggers a rebuild
    if std::env::var("PROFILE").as_deref() == Ok("debug") {
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins");
    println!("cargo:rerun-if-changed={}", dir.display());
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("bytecode");
    std::fs::create_dir_all(&out).unwrap();
    let lua = mlua::Lua::new();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("lua") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", p.display());
        let name = p.file_stem().unwrap().to_str().unwrap().to_string();
        let src = std::fs::read_to_string(&p).unwrap();
        let f = lua
            .load(&src)
            .set_name(format!("@builtin/{name}.lua"))
            .into_function()
            .unwrap_or_else(|e| panic!("compiling preset/plugins/{name}.lua: {e}"));
        std::fs::write(out.join(format!("{name}.luac")), f.dump(false)).unwrap();
    }
}
