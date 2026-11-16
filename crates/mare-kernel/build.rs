//! Embed the kernel's Lua libraries (`lua/`, currently the vendored cordis-lua, batch-10 CK-0
//! T4) as `(module name, source)` pairs in `kernel_lua.rs`, served by the `require` searcher
//! (`lua_env/modules.rs`). Only `.lua` files are embedded (`VENDOR`, `LICENSE`, `NOTICE` are not).

use std::fmt::Write as _;
use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("lua");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut mods = vec![];
    collect(&root, &root, &mut mods);
    mods.sort();
    let mut list = String::from("&[\n");
    for (module, rel) in mods {
        let p = root.join(&rel);
        println!("cargo:rerun-if-changed={}", p.display());
        let _ = writeln!(list, "    ({module:?}, include_str!({:?})),", p.display().to_string());
    }
    list.push(']');
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("kernel_lua.rs");
    std::fs::write(out, list).unwrap();
}

/// `(module name, path relative to lua/)` for every `.lua` below `dir` (`a/b.lua` → `a.b`,
/// `a/init.lua` → `a`).
fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            println!("cargo:rerun-if-changed={}", p.display());
            collect(root, &p, out);
        } else if p.extension().and_then(|s| s.to_str()) == Some("lua") {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let module = rel.trim_end_matches(".lua").trim_end_matches("/init").replace('/', ".");
            out.push((module, rel));
        }
    }
}
