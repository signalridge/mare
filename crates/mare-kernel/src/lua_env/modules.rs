//! Plugin implementation modules for `require`: `<plugin>/lua/` dirs and the built-in modules
//! (SPEC §3.2.1).

use std::collections::HashMap;
use std::path::PathBuf;

use mlua::{Table, Value};

use crate::bytecode::compile_cached;
use crate::{Kernel, Origin, PluginDef};

#[derive(Default)]
pub(crate) struct Modules {
    /// (plugin, `lua/` dir, the plugin's environment, env table pointer) — modules load into their owner's env
    dirs: Vec<(String, ModuleDir, mlua::RegistryKey, usize)>,
    owner: HashMap<String, String>,
    /// whether `require` serves the kernel libraries ([`KERNEL_LIBS`]); off unless a test
    /// enables it ([`Kernel::enable_kernel_libs`])
    kernel_libs: bool,
}

/// Where a plugin's implementation modules (SPEC §3.2.1, two layers) come from.
#[derive(Clone, PartialEq, Eq)]
enum ModuleDir {
    /// a directory plugin's own `lua/`: any module name
    Own(PathBuf),
    /// a built-in plugin (`preset/plugins/<name>.lua`): the shared `preset/plugins/lua/`, only
    /// modules named `<name>.…` (or `<name>` itself)
    Shared(PathBuf),
    /// a built-in plugin loaded from embedded bytecode: [`builtin_modules`], same naming rule
    Embedded,
}

/// Built-in implementation modules embedded in the binary: (module name, precompiled bytecode),
/// e.g. ("mcp.panel", …) for `preset/plugins/lua/mcp/panel.lua`. Set once by mare-plugin.
static BUILTIN_MODULES: std::sync::OnceLock<&'static [(&'static str, &'static [u8])]> = std::sync::OnceLock::new();

pub fn set_builtin_modules(m: &'static [(&'static str, &'static [u8])]) {
    let _ = BUILTIN_MODULES.set(m);
}

fn builtin_modules() -> &'static [(&'static str, &'static [u8])] {
    BUILTIN_MODULES.get().copied().unwrap_or(&[])
}

/// Whether module `name` belongs to the built-in plugin `plugin` (`plugin` or `plugin.…`).
fn owned_by(name: &str, plugin: &str) -> bool {
    name == plugin || name.strip_prefix(plugin).is_some_and(|r| r.starts_with('.'))
}

/// The one module every built-in may `require` besides its own (`preset/plugins/lua/
/// mare_lib.lua`): helpers the built-ins share instead of each keeping a copy. A reserved name
/// rather than a `mare.*` prelude, so the `mare` API stays as SPEC'd: like any built-in module
/// it is reachable by `require`, but it only wraps what every plugin already has through
/// `mare`. Served from the built-ins' module dirs only, in a fresh isolated env (not its first
/// caller's), recorded as owned by that caller so its /reload drops it.
const BUILTIN_SHARED: &[&str] = &["mare_lib"];

/// Whether `name` is (a module of) one of the [`BUILTIN_SHARED`] modules.
fn builtin_shared(name: &str) -> bool {
    BUILTIN_SHARED.iter().any(|shared| owned_by(name, shared))
}

/// Whether the built-in plugin `plugin` may load module `name`: its own, or a shared one.
fn builtin_may_require(name: &str, plugin: &str) -> bool {
    owned_by(name, plugin) || builtin_shared(name)
}

/// Libraries the kernel embeds from `crates/mare-kernel/lua/` (build.rs): the vendored
/// cordis-lua (`lua/cordis/VENDOR`, `scripts/vendor-cordis.sh`). Batch-10 CK-0: reachable only
/// where a test enabled them ([`Kernel::enable_kernel_libs`], e.g. `mare test`); plugins in a
/// normal run cannot `require` them until the kernel itself is built on them (CK-2).
/// `mare_kernel` is the kernel's own startup fragment on top of it (`lua/mare_kernel/boot.lua`);
/// requiring it gives only the boot function, the host primitives it needs come from Rust
/// ([`Kernel::cordis_boot`]).
const KERNEL_LIBS: &[&str] = &["cordis", "mare_kernel"];

/// `(module name, bytecode)` of every embedded kernel library module, compiled by build.rs under
/// the chunk name `@kernel/lua/<path>` with debug info kept.
static KERNEL_LUA: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/kernel_lua.rs"));

fn kernel_lib(name: &str) -> bool {
    KERNEL_LIBS.iter().any(|lib| owned_by(name, lib))
}

impl Kernel {
    /// Let `require` serve the kernel libraries ([`KERNEL_LIBS`]) in this kernel: the tree's
    /// plugins `require("cordis")`.
    pub fn enable_kernel_libs(&self) {
        self.0.modules.lock().unwrap().kernel_libs = true;
    }

    /// Test hosts only (`mare test`, the kernel tests): `require("mare_kernel.test").boot()`
    /// hands a test the booted host. A production host never registers it.
    pub fn expose_test_boot(&self) {
        self.enable_kernel_libs();
        let w = self.weak();
        let lua = self.lua();
        let result: mlua::Result<()> = (|| {
            let boot = lua.create_function(move |_, ()| match Self::from_weak(&w) {
                Some(k) => k.cordis_boot(),
                None => Err(mlua::Error::runtime("kernel gone")),
            })?;
            let module = lua.create_table()?;
            module.set("boot", boot)?;
            let loader = lua.create_function(move |_, ()| Ok(module.clone()))?;
            let package: Table = lua.globals().get("package")?;
            let preload: Table = package.get("preload")?;
            preload.set("mare_kernel.test", loader)
        })();
        if let Err(e) = result {
            tracing::warn!("mare_kernel.test unavailable: {e}");
        }
    }

    /// `require("review.run")` looks in every registered `<plugin>/lua/` dir (Neovim `lua/`
    /// layout), loading through the bytecode cache; the module is recorded as owned by that
    /// plugin so dispose / `/reload` can drop it from `package.loaded`.
    pub(crate) fn install_searcher(&self) -> mlua::Result<()> {
        let lua = self.lua();
        let w = self.weak();
        let searcher = lua.create_function(move |lua, name: String| {
            let Some(k) = Self::from_weak(&w) else { return Ok(mlua::MultiValue::new()) };
            let rel = name.replace('.', "/");
            // a kernel library: one copy per VM (package.loaded), owned by no plugin, in a
            // fresh isolated env like the shared built-in module
            if kernel_lib(&name) && k.0.modules.lock().unwrap().kernel_libs {
                let Some((_, code)) = KERNEL_LUA.iter().find(|(n, _)| *n == name) else {
                    let msg = format!("\n\tno kernel library module '{name}'");
                    return Ok(mlua::MultiValue::from_vec(vec![Value::String(lua.create_string(&msg)?)]));
                };
                let chunk_name = format!("@kernel/lua/{rel}.lua");
                let f = lua
                    .load(*code)
                    .set_mode(mlua::chunk::ChunkMode::Binary)
                    .set_name(chunk_name.clone())
                    .set_environment(mare_shared::lua::isolated_env(lua)?)
                    .into_function()?;
                return Ok(mlua::MultiValue::from_vec(vec![
                    Value::Function(f),
                    Value::String(lua.create_string(&chunk_name[1..])?),
                ]));
            }
            let dirs: Vec<(String, ModuleDir, Option<Table>)> = {
                let m = k.0.modules.lock().unwrap();
                m.dirs
                    .iter()
                    .map(|(p, d, env, _)| (p.clone(), d.clone(), lua.registry_value::<Table>(env).ok()))
                    .collect()
            };
            let mut tried = String::new();
            for (plugin, dir, mut env) in dirs {
                if builtin_shared(&name) && !matches!(dir, ModuleDir::Own(_)) {
                    env = Some(mare_shared::lua::isolated_env(lua)?);
                }
                let is_shared = matches!(dir, ModuleDir::Shared(_));
                let dir = match dir {
                    ModuleDir::Own(d) => d,
                    ModuleDir::Shared(d) if builtin_may_require(&name, &plugin) => d,
                    ModuleDir::Embedded if builtin_may_require(&name, &plugin) => {
                        let Some((_, code)) = builtin_modules().iter().find(|(n, _)| *n == name) else { continue };
                        let chunk_name = format!("@builtin/lua/{rel}.lua");
                        if plugin == "tools" && matches!(name.as_str(), "tools.pipeline" | "tools.pipeline_guard") {
                            mare_shared::trusted_callers::allow_consume_caller(lua, &chunk_name);
                        }
                        let mut chunk =
                            lua.load(*code).set_mode(mlua::chunk::ChunkMode::Binary).set_name(chunk_name.clone());
                        if let Some(env) = env {
                            chunk = chunk.set_environment(env);
                        }
                        let f = chunk.into_function()?;
                        k.0.modules.lock().unwrap().owner.insert(name.clone(), plugin.clone());
                        return Ok(mlua::MultiValue::from_vec(vec![
                            Value::Function(f),
                            Value::String(lua.create_string(&chunk_name[1..])?),
                        ]));
                    }
                    _ => continue,
                };
                for cand in [dir.join(format!("{rel}.lua")), dir.join(&rel).join("init.lua")] {
                    // Candidate metadata and the source/bytecode cache both derive from this
                    // path. A tool must not use the module loader to read around its policy.
                    mare_shared::exec_ctx::check_process_path(lua, "read", &cand.to_string_lossy())?;
                    if cand.is_file() {
                        let chunk_name = format!("@{}", cand.display());
                        if is_shared
                            && plugin == "tools"
                            && matches!(name.as_str(), "tools.pipeline" | "tools.pipeline_guard")
                        {
                            mare_shared::trusted_callers::allow_consume_caller(lua, &chunk_name);
                        }
                        let code = compile_cached(lua, &cand, &chunk_name)
                            .map_err(|e| mlua::Error::runtime(format!("loading module {name}: {e}")))?;
                        // the module runs in its plugin's isolated env (globals it sets stay
                        // with the plugin, reads fall back to _G) — like the plugin's init.lua
                        let mut chunk =
                            lua.load(&code[..]).set_mode(mlua::chunk::ChunkMode::Binary).set_name(chunk_name);
                        if let Some(env) = env {
                            chunk = chunk.set_environment(env);
                        }
                        let f = chunk.into_function()?;
                        k.0.modules.lock().unwrap().owner.insert(name.clone(), plugin.clone());
                        return Ok(mlua::MultiValue::from_vec(vec![
                            Value::Function(f),
                            Value::String(lua.create_string(cand.to_string_lossy().as_bytes())?),
                        ]));
                    }
                    let _ = std::fmt::Write::write_fmt(&mut tried, format_args!("\n\tno file '{}'", cand.display()));
                }
            }
            Ok(mlua::MultiValue::from_vec(vec![Value::String(lua.create_string(&tried)?)]))
        })?;
        let package: Table = lua.globals().get("package")?;
        let searchers: Table = package.get("searchers")?;
        // Only preload and mare's own module directories resolve `require` (SPEC §3.3: no
        // luarocks, pure-Lua dependencies are packages). Lua's default file searchers would look
        // in `package.path`, which starts with `./?.lua` — the working directory, i.e. an
        // untrusted project could plant a module that a plugin's `require` then runs — and in
        // system directories; the C searchers can't load anything in safe mode anyway.
        lua.load(
            r#"local s, f, package = ...
               for i = #s, 2, -1 do s[i] = nil end
               s[2] = f
               package.path, package.cpath = "", """#,
        )
        .set_name("@core/searchers")
        .call::<()>((searchers, searcher, package))?;
        Ok(())
    }

    /// Register a plugin's implementation modules for `require` (with the plugin's env): a
    /// directory plugin's `lua/` folder; for a built-in, its `<name>.*` modules in the shared
    /// `preset/plugins/lua/` (source tree, `MARE_DEV_PLUGINS`) or embedded in the binary.
    pub(crate) fn add_module_dir(&self, d: &PluginDef) {
        let Some(dir) = module_dir_of(d) else { return };
        let env_ptr = d.env.to_pointer() as usize;
        {
            let m = self.0.modules.lock().unwrap();
            if m.dirs.iter().any(|(n, prev_dir, _, prev_ptr)| n == &d.name && prev_dir == &dir && *prev_ptr == env_ptr)
            {
                return;
            }
        }
        let Ok(env) = self.lua().create_registry_value(d.env.clone()) else { return };
        let mut m = self.0.modules.lock().unwrap();
        m.dirs.retain(|(n, _, _, _)| n != &d.name);
        m.dirs.push((d.name.clone(), dir, env, env_ptr));
    }

    /// Feed `h` with what a plugin's `require` can load from its module dir (the files under a
    /// directory plugin's `lua/`; a built-in's `<name>.…` and shared modules), so a full reload
    /// can tell whether the plugin's implementation changed (CK-2, rows.rs `fingerprint`).
    /// Embedded modules cannot change while the process runs: their address and size suffice.
    pub(crate) fn hash_modules(d: &PluginDef, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        fn walk(
            dir: &std::path::Path,
            root: &std::path::Path,
            keep: &dyn Fn(&str) -> bool,
            h: &mut dyn FnMut(&std::path::Path, &str),
        ) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            let mut entries: Vec<_> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    walk(&p, root, keep, h);
                } else if p.extension().is_some_and(|e| e == "lua") {
                    let rel = p.strip_prefix(root).unwrap_or(&p).with_extension("");
                    let mut name = rel.to_string_lossy().replace(['/', '\\'], ".");
                    if let Some(s) = name.strip_suffix(".init") {
                        name = s.to_string();
                    }
                    if keep(&name) {
                        h(&p, &name);
                    }
                }
            }
        }
        // within a ModuleScan scope (one rows computation) each root is listed and each file read
        // once: every built-in shares one root, which a walk per plugin read ~50 times per reload
        let listed = |root: &std::path::Path| -> std::rc::Rc<Vec<(std::path::PathBuf, String)>> {
            if let Some(found) = MODULE_SCAN.with(|c| c.borrow().as_ref().and_then(|c| c.dirs.get(root).cloned())) {
                return found;
            }
            let mut out = vec![];
            walk(root, root, &|_| true, &mut |p, n| out.push((p.to_path_buf(), n.to_string())));
            let out = std::rc::Rc::new(out);
            MODULE_SCAN.with(|c| {
                if let Some(c) = c.borrow_mut().as_mut() {
                    c.dirs.insert(root.to_path_buf(), out.clone());
                }
            });
            out
        };
        let digest = |p: &std::path::Path| -> u64 {
            if let Some(found) = MODULE_SCAN.with(|c| c.borrow().as_ref().and_then(|c| c.files.get(p).copied())) {
                return found;
            }
            let mut f = std::collections::hash_map::DefaultHasher::new();
            std::fs::read(p).unwrap_or_default().hash(&mut f);
            let found = std::hash::Hasher::finish(&f);
            MODULE_SCAN.with(|c| {
                if let Some(c) = c.borrow_mut().as_mut() {
                    c.files.insert(p.to_path_buf(), found);
                }
            });
            found
        };
        let mut hash_root = |root: &std::path::Path, keep: &dyn Fn(&str) -> bool| {
            for (p, name) in listed(root).iter().filter(|(_, n)| keep(n)) {
                name.hash(h);
                digest(p).hash(h);
            }
        };
        match module_dir_of(d) {
            Some(ModuleDir::Own(root)) => hash_root(&root, &|_| true),
            Some(ModuleDir::Shared(root)) => hash_root(&root, &|n| builtin_may_require(n, &d.name)),
            Some(ModuleDir::Embedded) => {
                for (n, code) in builtin_modules().iter().filter(|(n, _)| builtin_may_require(n, &d.name)) {
                    n.hash(h);
                    (code.as_ptr() as usize, code.len()).hash(h);
                }
            }
            None => {}
        }
    }
}

/// The module files seen within one rows computation ([`ModuleScan::scope`]): each root's listing
/// and each file's content digest, so a reload walks and reads them once. Outside a scope nothing
/// is cached and every call reads the disk, so an edit between two reloads is always seen.
#[derive(Default)]
pub(crate) struct ModuleScan {
    dirs: HashMap<std::path::PathBuf, std::rc::Rc<Vec<(std::path::PathBuf, String)>>>,
    files: HashMap<std::path::PathBuf, u64>,
}

thread_local! {
    static MODULE_SCAN: std::cell::RefCell<Option<ModuleScan>> = const { std::cell::RefCell::new(None) };
}

impl ModuleScan {
    /// Run `f` with module listings and file digests cached for its duration (nested scopes share
    /// the outermost one).
    pub(crate) fn scope<T>(f: impl FnOnce() -> T) -> T {
        struct Reset(bool);
        impl Drop for Reset {
            fn drop(&mut self) {
                if self.0 {
                    MODULE_SCAN.with(|c| *c.borrow_mut() = None);
                }
            }
        }
        let outer = MODULE_SCAN.with(|c| {
            let mut c = c.borrow_mut();
            let fresh = c.is_none();
            if fresh {
                *c = Some(Self::default());
            }
            fresh
        });
        let _reset = Reset(outer);
        f()
    }
}

/// Where `d`'s implementation modules come from, if it has any.
fn module_dir_of(d: &PluginDef) -> Option<ModuleDir> {
    {
        match &d.source.path {
            Some(p) if p.is_dir() => p.join("lua").is_dir().then(|| ModuleDir::Own(p.join("lua"))),
            Some(p) if d.source.origin == Origin::Builtin => {
                p.parent().map(|dir| dir.join("lua")).filter(|l| l.is_dir()).map(ModuleDir::Shared)
            }
            None if d.source.origin == Origin::Builtin && d.source.code.is_some() => {
                builtin_modules().iter().any(|(n, _)| builtin_may_require(n, &d.name)).then_some(ModuleDir::Embedded)
            }
            _ => None,
        }
    }
}

impl Kernel {
    /// Whether plugin `name`'s lua/ dir is registered with the module searcher (tests).
    #[doc(hidden)]
    pub fn module_dir_registered(&self, name: &str) -> bool {
        self.0.modules.lock().unwrap().dirs.iter().any(|(n, _, _, _)| n == name)
    }

    /// Drop a plugin's modules from `package.loaded` (lazy.nvim `deactivate`).
    pub(crate) fn unload_modules(&self, plugin: &str) {
        let names: Vec<String> = {
            let mut m = self.0.modules.lock().unwrap();
            let names: Vec<String> = m.owner.iter().filter(|(_, p)| *p == plugin).map(|(n, _)| n.clone()).collect();
            for n in &names {
                m.owner.remove(n);
            }
            m.dirs.retain(|(n, _, _, _)| n != plugin);
            names
        };
        if names.is_empty() {
            return;
        }
        if let Ok(package) = self.lua().globals().get::<Table>("package")
            && let Ok(loaded) = package.get::<Table>("loaded")
        {
            for n in names {
                let _ = loaded.set(n, Value::Nil);
            }
        }
    }
}

#[cfg(test)]
mod kernel_bytecode_tests {
    use super::KERNEL_LUA;

    /// The embedded kernel bytecode is exactly what the vendored source compiles to under the
    /// searcher's chunk name, and keeps its debug info (CK-2 startup, ck2-interface §12): loading
    /// the bytecode instead of compiling the source changes nothing but the startup cost.
    #[test]
    fn embedded_bytecode_is_the_source_compiled_with_the_same_chunk_name() {
        let lua = mlua::Lua::new();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("lua");
        assert!(KERNEL_LUA.len() > 20, "the kernel libraries are embedded");
        for (module, code) in KERNEL_LUA {
            let rel = module.replace('.', "/");
            let file = [root.join(format!("{rel}.lua")), root.join(rel.clone()).join("init.lua")]
                .into_iter()
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("no source for {module}"));
            let chunk = format!("@kernel/lua/{rel}.lua");
            let src = std::fs::read_to_string(&file).unwrap();
            let compiled = lua.load(&src).set_name(chunk.clone()).into_function().unwrap();
            assert!(compiled.dump(false) == *code, "{module}: the embedded bytecode is not its source compiled");
            let loaded = lua.load(*code).set_mode(mlua::chunk::ChunkMode::Binary).into_function().unwrap();
            assert_eq!(loaded.info().source.as_deref(), Some(chunk.as_str()), "{module}: chunk name");
        }
    }

    /// An error raised in a kernel module still names its file and line (debug info kept).
    #[test]
    fn an_error_in_kernel_bytecode_reports_file_and_line() {
        let lua = mlua::Lua::new();
        let (_, code) = KERNEL_LUA.iter().find(|(n, _)| *n == "cordis.fiber").expect("cordis.fiber");
        let loaded = lua.load(*code).set_mode(mlua::chunk::ChunkMode::Binary).into_function().unwrap();
        // the module needs its requires; calling it without them fails inside the chunk, at a line
        let err = loaded.call::<mlua::Value>(()).unwrap_err().to_string();
        assert!(err.contains("kernel/lua/cordis/fiber.lua:"), "{err}");
    }
}
