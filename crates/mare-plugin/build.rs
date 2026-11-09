//! Precompile the built-in Lua plugins to bytecode with the same vendored Lua 5.5 the binary
//! uses (SPEC §3.2.1). The bytecode keeps debug info (line numbers in errors).

use std::fmt::Write as _;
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
    // implementation modules of the two-layer built-ins (SPEC §3.2.1): preset/plugins/lua/
    // <plugin>/<mod>.lua → module "<plugin>.<mod>", compiled and listed in builtin_modules.rs
    // (`(module name, source, bytecode)`, embedded by loader.rs)
    let lua_dir = dir.join("lua");
    println!("cargo:rerun-if-changed={}", lua_dir.display());
    let mut mods = vec![];
    collect(&lua_dir, &lua_dir, &mut mods);
    mods.sort();
    let mut list = String::from("&[\n");
    for (module, rel) in mods {
        let p = lua_dir.join(&rel);
        println!("cargo:rerun-if-changed={}", p.display());
        let src = std::fs::read_to_string(&p).unwrap();
        let f = lua
            .load(&src)
            .set_name(format!("@builtin/lua/{rel}"))
            .into_function()
            .unwrap_or_else(|e| panic!("compiling preset/plugins/lua/{rel}: {e}"));
        let luac = out.join("lua").join(rel.replace(".lua", ".luac"));
        std::fs::create_dir_all(luac.parent().unwrap()).unwrap();
        std::fs::write(&luac, f.dump(false)).unwrap();
        let _ = writeln!(
            list,
            "    ({module:?}, include_str!({:?}), include_bytes!({:?}) as &[u8]),",
            p.display().to_string(),
            luac.display().to_string()
        );
    }
    list.push(']');
    std::fs::write(Path::new(&std::env::var("OUT_DIR").unwrap()).join("builtin_modules.rs"), list).unwrap();
}

/// `(module name, path relative to lua/)` for every `.lua` below `dir` (`a/b.lua` → `a.b`,
/// `a/init.lua` → `a`).
fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(root, &p, out);
        } else if p.extension().and_then(|s| s.to_str()) == Some("lua") {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let module = rel.trim_end_matches(".lua").trim_end_matches("/init").replace('/', ".");
            out.push((module, rel));
        }
    }
}
