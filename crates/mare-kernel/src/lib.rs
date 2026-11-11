//! Plugin kernel (Cordis-style).
//!
//! * every plugin gets its own `ctx`; everything registered through it is reclaimed on dispose
//! * services: `ctx:provide(name, impl)` / `inject = {...}`; later providers shadow earlier ones
//! * events: `emit` (notify all), `bail` (first non-nil wins), `waterfall` (sequential rewrite)
//! * static dependency resolution at startup (topological sort, cycles are an error)
//! * `/reload [plugin]` disposes and re-applies (plus dependents)

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use mlua::{
    AnyUserData, Function, IntoLua, Lua, LuaSerdeExt, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value,
};
use tokio::task::AbortHandle;

use mare_shared::lua::{json_to_lua, lua_to_json};

mod overrides;
mod problems;

pub use overrides::OverrideRefusal;

/// Where a plugin definition came from (load order = precedence order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Builtin,
    Package,
    User,
    Project,
}

impl Origin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Package => "package",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// Plugin source: embedded string or on-disk file (reloadable).
#[derive(Clone, Debug)]
pub struct PluginSource {
    pub name_hint: String,
    pub origin: Origin,
    pub path: Option<PathBuf>,
    /// embedded code: Lua source or precompiled bytecode
    pub code: Option<&'static [u8]>,
}

impl PluginSource {
    pub fn file(&self) -> Option<PathBuf> {
        self.path.as_ref().map(|p| if p.is_dir() { p.join("init.lua") } else { p.clone() })
    }

    /// Source text (embedded bytecode yields an empty string; use `bytes` to load).
    pub fn read(&self) -> anyhow::Result<String> {
        if let Some(p) = self.file() {
            return Ok(std::fs::read_to_string(&p)?);
        }
        Ok(self.code.and_then(|c| std::str::from_utf8(c).ok()).unwrap_or("").to_string())
    }

    /// Loadable chunk: on-disk plugins go through the bytecode cache (Neovim `vim.loader`
    /// style: ~/.cache/mare/luac, keyed by path, valid for the same mtime + size + mare version).
    pub fn bytes(&self, lua: &Lua) -> anyhow::Result<Vec<u8>> {
        match self.file() {
            Some(path) => compile_cached(lua, &path, &self.chunk_name()),
            None => Ok(self.code.unwrap_or(b"").to_vec()),
        }
    }
    pub fn chunk_name(&self) -> String {
        match &self.path {
            Some(p) => format!("@{}", p.display()),
            None => format!("@builtin/{}.lua", self.name_hint),
        }
    }
}

/// A loaded (evaluated) plugin definition.
#[derive(Clone)]
pub struct PluginDef {
    pub name: String,
    pub source: PluginSource,
    pub table: Table,
    /// the plugin's isolated environment; modules it `require`s from its `lua/` dir run in it
    pub env: Table,
    pub inject: Vec<String>,
    pub optional: Vec<String>,
    pub provide: Vec<String>,
    /// `override = true`: may replace a same-name definition from a lower origin (SPEC §3.5.1)
    pub overrides: bool,
    /// the origin of the definition this one replaced (set when the definitions are merged)
    pub replaced: Option<Origin>,
}

struct Listener {
    id: u64,
    ctx: u64,
    priority: i64,
    func: Function,
    /// policy dispatch: a listener that hasn't answered within this counts as `deny`
    timeout: Option<std::time::Duration>,
    /// policy dispatch: stateful checks hold one decision slot; only the first registered
    /// listener of a slot decides (`ctx:on(ev, f, {slot = "fs-observation"})`, SPEC §3.2)
    slot: Option<String>,
    /// `ctx:on(ev, f, {once = true})` / `ctx:once(ev, f)`: removed before its first call
    /// (Cordis `events.ts` `once`)
    once: bool,
}

struct ServiceEntry {
    ctx: u64,
    /// (origin priority, load index): builtin < package < user < project, then load order
    rank: (u8, usize),
    value: Value,
}

struct CtxState {
    plugin: String,
    rank: (u8, usize),
    disposers: Vec<Function>,
    tasks: Vec<AbortHandle>,
    disposed: bool,
    config: Option<Table>,
}

#[derive(Debug, Clone)]
pub struct TapEvent {
    pub name: String,
    pub payload: serde_json::Value,
}

/// Capacity of each tap (the event stream a frontend reads: TUI, headless, RPC, ACP, peers,
/// child agents). Bounded so a frontend that stops reading can't grow mare's memory without
/// limit; see [`Kernel::add_tap`] for what happens when one is full.
pub const TAP_CAPACITY: usize = 4096;

/// How long a must-deliver event waits for room in a full tap before it is dropped (counted).
const TAP_BLOCK_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone)]
struct Tap {
    tx: tokio::sync::mpsc::Sender<TapEvent>,
    /// events dropped since the last delivery: reported as one `kernel/tap-dropped {count}`
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

/// Events a tap never drops: security votes and their outcomes, turn and session boundaries,
/// shutdown — frontends decide exit codes and approvals on them. Everything else (streaming
/// deltas, status, UI notices) is dropped when the tap is full and coalesced into one
/// `kernel/tap-dropped {count}` event.
fn must_deliver(event: &str) -> bool {
    event.ends_with("/approval-result")
        || event.ends_with("/approval")
        || matches!(event, "tool/before" | "tool/rewrite" | "agent/turn-end" | "app/shutdown" | "trust/changed")
        || event.starts_with("session/")
}

#[derive(Default)]
struct State {
    next_id: u64,
    defs: Vec<PluginDef>,
    /// plugin name -> ctx id (active only)
    active: HashMap<String, u64>,
    /// activation order (names)
    order: Vec<String>,
    listeners: HashMap<String, Vec<Listener>>,
    services: HashMap<String, Vec<ServiceEntry>>,
    ctxs: HashMap<u64, CtxState>,
    taps: Vec<Tap>,
    /// failures / skips for diagnostics
    problems: Vec<String>,
    /// (plugin, what failed) -> how often: a handler error is notified once and counted after
    /// that (SPEC §3.2 错误隔离; deduplicated like WezTerm's single error window)
    handler_errors: HashMap<(String, String), u32>,
}

pub struct KernelInner {
    lua: Lua,
    /// plugin implementation modules (two-layer plugins, SPEC §3.2.1): `<plugin>/lua/` dirs
    /// searched by `require`, and which plugin owns each loaded module (cleared on dispose)
    modules: Mutex<Modules>,
    state: Mutex<State>,
    config: Mutex<serde_json::Value>,
    make_proxy: Function,
    /// number of reloads in progress: tool calls wait until it drops to 0 (SPEC §3.6)
    reloading: tokio::sync::watch::Sender<u32>,
    reload_gate: Arc<tokio::sync::Mutex<()>>,
    reload_generation: AtomicU64,
    reload_incomplete: Mutex<std::collections::BTreeSet<String>>,
    disposals: Mutex<HashMap<u64, tokio::sync::watch::Receiver<bool>>>,
}

#[derive(Default)]
struct Modules {
    /// (plugin, `lua/` dir, the plugin's environment) — modules load into their owner's env
    dirs: Vec<(String, ModuleDir, mlua::RegistryKey)>,
    owner: HashMap<String, String>,
}

/// Where a plugin's implementation modules (SPEC §3.2.1, two layers) come from.
#[derive(Clone)]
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
const BUILTIN_SHARED: &str = "mare_lib";

/// Whether the built-in plugin `plugin` may load module `name`: its own, or the shared one.
fn builtin_may_require(name: &str, plugin: &str) -> bool {
    owned_by(name, plugin) || owned_by(name, BUILTIN_SHARED)
}

#[derive(Clone)]
pub struct Kernel(pub Arc<KernelInner>);

/// What a plugin file's top level may read (SPEC §3.2.1: it may only `return { ... }`): the
/// pure standard library, enough for constant tables built from other constants.
const TOP_LEVEL_GLOBALS: &[&str] = &[
    "assert",
    "error",
    "getmetatable",
    "ipairs",
    "math",
    "next",
    "pairs",
    "pcall",
    "rawequal",
    "rawget",
    "rawlen",
    "select",
    "setmetatable",
    "string",
    "table",
    "tonumber",
    "tostring",
    "type",
    "utf8",
    "xpcall",
];

/// The metatable a plugin's env carries while its file's top level runs ([`Kernel::load_def`]):
/// reads outside [`TOP_LEVEL_GLOBALS`] and every global write raise. Built once per Lua state.
fn top_level_guard(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "mare.top_level_guard";
    if let Ok(t) = lua.named_registry_value::<Table>(KEY) {
        return Ok(t);
    }
    let allowed = lua.create_table()?;
    for n in TOP_LEVEL_GLOBALS {
        allowed.set(*n, true)?;
    }
    let meta: Table = lua
        .load(
            r#"local allowed, G = ...
            local msg = "the top level of a plugin file may only `return { ... }` (it %s `%s`); "
                .. "do that work in `apply` (SPEC §3.2.1)"
            return {
                __index = function(_, k)
                    if allowed[k] then
                        return G[k]
                    end
                    error(msg:format("reads", tostring(k)), 2)
                end,
                __newindex = function(_, k)
                    error(msg:format("sets", tostring(k)), 2)
                end,
            }"#,
        )
        .set_name("=mare top-level guard")
        .call((allowed, lua.globals()))?;
    lua.set_named_registry_value(KEY, &meta)?;
    Ok(meta)
}

/// Outcome of a reload, including failures recovered by restoring an old definition.
pub struct ReloadReport {
    pub applied: Vec<String>,
    pub failures: Vec<String>,
}

const PRELUDE: &str = r#"
-- Service references resolve on every access and every call (SPEC §3.2): a proxy is bound to
-- (service name, caller ctx), not to one implementation, so when the provider is disposed or
-- shadowed, the next call goes to whoever provides the service now. Proxies are cached per
-- (caller, name); bound methods are memoized per method name.
local resolve -- set by the kernel: name -> current implementation (or nil)
local cache = setmetatable({}, { __mode = "k" })
local NOCALLER = {}
local function current(name)
  local impl = resolve(name)
  if impl == nil then error(("service `%s` is no longer available"):format(name), 3) end
  return impl
end
local function make_proxy(name, caller)
  local impl = resolve(name)
  if type(impl) ~= "table" then return impl end
  local key = caller == nil and NOCALLER or caller
  local by_caller = cache[key]
  if not by_caller then
    by_caller = {}
    cache[key] = by_caller
  end
  local p = by_caller[name]
  if p then return p end
  local bound = {}
  p = setmetatable({}, {
    __index = function(_, k)
      local v = current(name)[k]
      if type(v) ~= "function" then return v end
      local b = bound[k]
      if not b then
        -- resolved again at call time: a method reference kept across a provider change
        -- still reaches the live implementation
        b = function(_, ...)
          local cur = current(name)
          local fn = cur[k]
          if type(fn) ~= "function" then
            error(("service `%s` has no method `%s`"):format(name, tostring(k)), 2)
          end
          return fn(cur, caller, ...)
        end
        bound[k] = b
      end
      return b
    end,
    __newindex = function(_, k, v) current(name)[k] = v end,
    __tostring = function() return "service proxy: " .. name end,
  })
  by_caller[name] = p
  return p
end
return make_proxy, function(f) resolve = f end
"#;

impl Kernel {
    pub fn new(lua: Lua, config: serde_json::Value) -> mlua::Result<Self> {
        let (make_proxy, set_resolver): (Function, Function) = lua.load(PRELUDE).set_name("@kernel/prelude").eval()?;
        // !Send by design (actor model: one thread owns the VM); Arc for Weak back-references.
        #[allow(clippy::arc_with_non_send_sync)]
        let k = Self(Arc::new(KernelInner {
            lua,
            modules: Mutex::new(Modules::default()),
            state: Mutex::new(State { next_id: 1, ..Default::default() }),
            config: Mutex::new(config),
            make_proxy,
            reloading: tokio::sync::watch::channel(0).0,
            reload_gate: Arc::new(tokio::sync::Mutex::new(())),
            reload_generation: AtomicU64::new(0),
            reload_incomplete: Mutex::new(std::collections::BTreeSet::new()),
            disposals: Mutex::new(HashMap::new()),
        }));
        k.install_searcher()?;
        k.install_globals()?;
        // proxies look up the current provider through this on every access (SPEC §3.2)
        let w = k.weak();
        set_resolver.call::<()>(k.lua().create_function(move |_, name: String| {
            Ok(Self::from_weak(&w).and_then(|k| k.service(&name)).unwrap_or(Value::Nil))
        })?)?;
        Ok(k)
    }

    /// `mare.g` (SPEC §3.6 part five, hot reload item 6; WezTerm `wezterm.GLOBAL`, Neovim
    /// `vim.g`): one table owned by the kernel for state that must survive `/reload` (plugins are
    /// re-applied in the same Lua state, so the table lives on) and is gone when mare exits. Only
    /// strings, numbers, booleans and tables (WezTerm's restriction); values are copied in and
    /// reads return copies, so a plugin can't keep a live reference into another's state. No
    /// read-modify-write lock: the last writer wins — key by plugin name.
    fn install_globals(&self) -> mlua::Result<()> {
        let lua = self.lua();
        let Ok(mare) = lua.globals().get::<Table>("mare") else { return Ok(()) };
        if mare.raw_get::<Value>("g")? != Value::Nil {
            return Ok(());
        }
        let g: Table = lua
            .load(
                r#"
local store = {}
local function copy(v, seen, depth)
  local t = type(v)
  if t == "string" or t == "number" or t == "boolean" or t == "nil" then return v end
  if t ~= "table" then error("mare.g only stores strings, numbers, booleans and tables (got " .. t .. ")", 3) end
  if depth > 64 then error("mare.g: table nested too deeply", 3) end
  if seen[v] then error("mare.g: tables with cycles can't be stored", 3) end
  seen[v] = true
  local out = {}
  for k, x in pairs(v) do
    local kt = type(k)
    if kt ~= "string" and kt ~= "number" then error("mare.g: table keys must be strings or numbers", 3) end
    out[k] = copy(x, seen, depth + 1)
  end
  seen[v] = nil
  return out
end
return setmetatable({}, {
  __index = function(_, k) return copy(store[k], {}, 0) end,
  __newindex = function(_, k, v) store[k] = copy(v, {}, 0) end,
  __pairs = function()
    local snap = copy(store, {}, 0)
    return next, snap, nil
  end,
  __metatable = false,
})
"#,
            )
            .set_name("@kernel/mare.g")
            .eval()?;
        mare.raw_set("g", g)?;
        // mare.loader.reset([path]) / mare.loader.prune() (Neovim vim.loader, SPEC §3.3)
        let loader = lua.create_table()?;
        loader.set(
            "reset",
            lua.create_function(|_, path: Option<String>| Ok(loader_reset(path.as_deref().map(std::path::Path::new))))?,
        )?;
        loader.set("prune", lua.create_function(|_, ()| Ok(loader_prune()))?)?;
        mare.raw_set("loader", loader)
    }

    /// `require("review.run")` looks in every registered `<plugin>/lua/` dir (Neovim `lua/`
    /// layout), loading through the bytecode cache; the module is recorded as owned by that
    /// plugin so dispose / `/reload` can drop it from `package.loaded`.
    fn install_searcher(&self) -> mlua::Result<()> {
        let lua = self.lua();
        let w = self.weak();
        let searcher = lua.create_function(move |lua, name: String| {
            let Some(k) = Self::from_weak(&w) else { return Ok(mlua::MultiValue::new()) };
            let rel = name.replace('.', "/");
            let dirs: Vec<(String, ModuleDir, Option<Table>)> = {
                let m = k.0.modules.lock().unwrap();
                m.dirs.iter().map(|(p, d, env)| (p.clone(), d.clone(), lua.registry_value::<Table>(env).ok())).collect()
            };
            let mut tried = String::new();
            for (plugin, dir, mut env) in dirs {
                if owned_by(&name, BUILTIN_SHARED) && !matches!(dir, ModuleDir::Own(_)) {
                    env = Some(mare_shared::lua::isolated_env(lua)?);
                }
                let dir = match dir {
                    ModuleDir::Own(d) => d,
                    ModuleDir::Shared(d) if builtin_may_require(&name, &plugin) => d,
                    ModuleDir::Embedded if builtin_may_require(&name, &plugin) => {
                        let Some((_, code)) = builtin_modules().iter().find(|(n, _)| *n == name) else { continue };
                        let chunk_name = format!("@builtin/lua/{rel}.lua");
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
                    if cand.is_file() {
                        let code = compile_cached(lua, &cand, &format!("@{}", cand.display()))
                            .map_err(|e| mlua::Error::runtime(format!("loading module {name}: {e}")))?;
                        // the module runs in its plugin's isolated env (globals it sets stay
                        // with the plugin, reads fall back to _G) — like the plugin's init.lua
                        let mut chunk = lua
                            .load(&code[..])
                            .set_mode(mlua::chunk::ChunkMode::Binary)
                            .set_name(format!("@{}", cand.display()));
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
    fn add_module_dir(&self, d: &PluginDef) {
        let dir = match &d.source.path {
            Some(p) if p.is_dir() => p.join("lua").is_dir().then(|| ModuleDir::Own(p.join("lua"))),
            Some(p) if d.source.origin == Origin::Builtin => {
                p.parent().map(|dir| dir.join("lua")).filter(|l| l.is_dir()).map(ModuleDir::Shared)
            }
            None if d.source.origin == Origin::Builtin && d.source.code.is_some() => {
                builtin_modules().iter().any(|(n, _)| builtin_may_require(n, &d.name)).then_some(ModuleDir::Embedded)
            }
            _ => None,
        };
        let Some(dir) = dir else { return };
        let Ok(env) = self.lua().create_registry_value(d.env.clone()) else { return };
        let mut m = self.0.modules.lock().unwrap();
        m.dirs.retain(|(n, _, _)| n != &d.name);
        m.dirs.push((d.name.clone(), dir, env));
    }

    /// Drop a plugin's modules from `package.loaded` (lazy.nvim `deactivate`).
    fn unload_modules(&self, plugin: &str) {
        let names: Vec<String> = {
            let mut m = self.0.modules.lock().unwrap();
            let names: Vec<String> = m.owner.iter().filter(|(_, p)| *p == plugin).map(|(n, _)| n.clone()).collect();
            for n in &names {
                m.owner.remove(n);
            }
            m.dirs.retain(|(n, _, _)| n != plugin);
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

    pub fn lua(&self) -> &Lua {
        &self.0.lua
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn weak(&self) -> Weak<KernelInner> {
        Arc::downgrade(&self.0)
    }

    pub fn from_weak(w: &Weak<KernelInner>) -> Option<Self> {
        w.upgrade().map(Kernel)
    }

    /// Subscribe a frontend to every kernel event. The channel is bounded (create it with
    /// [`TAP_CAPACITY`]); when it is full, policy-dispatched and other must-deliver events
    /// (approvals and their results, turn / session boundaries, shutdown) wait for room — the
    /// producer blocks, up to 5 s — while the rest are dropped and reported as one
    /// `kernel/tap-dropped {count}` event once there is room again.
    pub fn add_tap(&self, tx: tokio::sync::mpsc::Sender<TapEvent>) {
        self.st().taps.push(Tap { tx, dropped: Default::default() });
    }

    pub fn problems(&self) -> Vec<String> {
        self.st().problems.clone()
    }

    /// Record a startup problem from outside the plugin system (e.g. a package that couldn't be
    /// installed); shown with the plugin problems.
    pub fn add_problem(&self, msg: String) {
        self.st().problems.push(msg);
    }

    pub fn set_config(&self, t: serde_json::Value) {
        *self.0.config.lock().unwrap() = t;
    }

    pub fn config(&self) -> serde_json::Value {
        self.0.config.lock().unwrap().clone()
    }

    // ------------------------------------------------------------------
    // definitions & resolution
    // ------------------------------------------------------------------

    /// Evaluate a plugin source into a definition.
    pub fn load_def(&self, src: &PluginSource) -> anyhow::Result<PluginDef> {
        let lua = self.lua();
        let code = src.bytes(lua).map_err(|e| anyhow::anyhow!("loading plugin {}: {e}", src.name_hint))?;
        // every plugin runs in its own environment table (globals isolated, reads fall back to _G)
        let env = mare_shared::lua::isolated_env(lua)?;
        let mode =
            if code.starts_with(b"\x1bLua") { mlua::chunk::ChunkMode::Binary } else { mlua::chunk::ChunkMode::Text };
        // SPEC §3.2.1 stage 2: a plugin file's top level may only `return { ... }`; the work goes
        // in `apply`. While the chunk runs its env answers only pure standard-library names and
        // refuses every other read (`mare`, `require`, io, ...) and every global write; the
        // normal metatable comes back before anything in the returned table runs.
        let normal = env.metatable();
        env.set_metatable(Some(top_level_guard(lua)?))?;
        let chunk_name = src.chunk_name();
        let file = chunk_name.trim_start_matches('@');
        let value =
            lua.load(&code[..]).set_mode(mode).set_name(&chunk_name).set_environment(env.clone()).eval::<Value>();
        env.set_metatable(normal)?;
        let table = match value.map_err(|e| anyhow::anyhow!("loading plugin {} ({file}): {e}", src.name_hint))? {
            Value::Table(t) => t,
            other => anyhow::bail!(
                "loading plugin {} ({file}): a plugin file must end in `return {{ ... }}` (it returned {})",
                src.name_hint,
                other.type_name()
            ),
        };
        let name: String = table.get::<Option<String>>("name")?.unwrap_or_else(|| src.name_hint.clone());
        let list = |key: &str| -> anyhow::Result<Vec<String>> {
            Ok(match table.get::<Value>(key)? {
                Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?,
                Value::String(s) => vec![s.to_str()?.to_string()],
                _ => vec![],
            })
        };
        let inject = list("inject")?;
        let optional = list("optional")?;
        let provide = list("provide")?;
        let overrides = table.get::<Option<bool>>("override")?.unwrap_or(false);
        Ok(PluginDef { name, source: src.clone(), table, env, inject, optional, provide, overrides, replaced: None })
    }

    /// Register definitions. A later definition with the same name replaces an earlier one
    /// only with `override = true` ([`OverrideRefusal`]); the refused ones are recorded as
    /// problems and returned (a warning, not an essential-plugin failure).
    pub fn set_defs(&self, defs: Vec<PluginDef>) -> Vec<OverrideRefusal> {
        let mut out: Vec<PluginDef> = Vec::new();
        let (_, refused) = overrides::merge(&mut out, defs);
        let mut st = self.st();
        st.defs = out;
        st.problems.extend(refused.iter().map(OverrideRefusal::message));
        refused
    }

    /// Add definitions to the running set (same-name rule as [`Self::set_defs`]). Returns the
    /// names that replaced a definition (the caller reloads those, [`Self::reload`], and starts
    /// the new ones, [`Self::start`] skips active plugins) and the refusals. Used when a project
    /// becomes trusted mid-session (SPEC §3.3 part four).
    pub fn merge_defs(&self, defs: Vec<PluginDef>) -> (Vec<String>, Vec<OverrideRefusal>) {
        let mut st = self.st();
        let (replaced, refused) = overrides::merge(&mut st.defs, defs);
        st.problems.extend(refused.iter().map(OverrideRefusal::message));
        (replaced, refused)
    }

    /// Make the definition set match `defs` (a full `/reload` after packages changed, SPEC §3.3
    /// "`/reload` 也处理新增和删除的包"): plugins no longer defined are disposed and dropped,
    /// new ones are added (the caller starts them), and a name now coming from another source
    /// (a package plugin removed, so the builtin is back) gets that definition. Returns
    /// (added, removed, replaced, refused); the refusals ([`OverrideRefusal`]) are also recorded
    /// as problems.
    pub async fn sync_defs(
        &self,
        defs: Vec<PluginDef>,
    ) -> (Vec<String>, Vec<String>, Vec<String>, Vec<OverrideRefusal>) {
        let mut wanted: Vec<PluginDef> = Vec::new();
        let (_, refused) = overrides::merge(&mut wanted, defs);
        self.st().problems.extend(refused.iter().map(OverrideRefusal::message));
        let current = self.st().defs.clone();
        let removed: Vec<String> =
            current.iter().filter(|c| !wanted.iter().any(|w| w.name == c.name)).map(|c| c.name.clone()).collect();
        let order = self.st().order.clone();
        for n in order.iter().rev().filter(|n| removed.contains(n)) {
            self.dispose_plugin(n).await;
        }
        let mut added = vec![];
        let mut replaced = vec![];
        let mut st = self.st();
        st.defs.retain(|d| !removed.contains(&d.name));
        for w in wanted {
            match st.defs.iter().position(|d| d.name == w.name) {
                Some(pos) => {
                    let same =
                        st.defs[pos].source.path == w.source.path && st.defs[pos].source.origin == w.source.origin;
                    if !same {
                        replaced.push(w.name.clone());
                        st.defs[pos] = w;
                    }
                }
                None => {
                    added.push(w.name.clone());
                    st.defs.push(w);
                }
            }
        }
        (added, removed, replaced, refused)
    }

    pub fn def_names(&self) -> Vec<String> {
        self.st().defs.iter().map(|d| d.name.clone()).collect()
    }

    /// The registered definition named `name` (the one that runs or would run).
    pub fn def(&self, name: &str) -> Option<PluginDef> {
        self.st().defs.iter().find(|d| d.name == name).cloned()
    }

    /// The plugins that replaced a same-name definition (`override = true`): (name, the origin
    /// they replaced), for `/plugins` and `mare doctor`.
    pub fn plugin_overrides(&self) -> Vec<(String, Origin)> {
        self.st().defs.iter().filter_map(|d| d.replaced.map(|o| (d.name.clone(), o))).collect()
    }

    /// Plugin list with status, for `/plugins`.
    pub fn plugin_status(&self) -> Vec<(String, String, bool)> {
        let st = self.st();
        st.defs
            .iter()
            .map(|d| (d.name.clone(), d.source.origin.as_str().to_string(), st.active.contains_key(&d.name)))
            .collect()
    }

    /// Topologically sort definitions. Required injections are hard edges (every provider of
    /// an injected service applies first); optional injections only adjust the order and are
    /// skipped when they would close a cycle. Plugins caught in a required cycle (or depending
    /// on one) are returned as failures — the rest still start (error isolation, SPEC §3.2).
    pub fn resolve_partial(defs: &[PluginDef]) -> (Vec<usize>, Vec<(usize, String)>) {
        let n = defs.len();
        let mut adj: Vec<HashSet<usize>> = vec![HashSet::new(); n];
        let providers = |s: &String, i: usize| -> Vec<usize> {
            defs.iter().enumerate().filter(|(j, p)| *j != i && p.provide.contains(s)).map(|(j, _)| j).collect()
        };
        for (i, d) in defs.iter().enumerate() {
            for s in &d.inject {
                for j in providers(s, i) {
                    adj[j].insert(i);
                }
            }
        }
        fn kahn(adj: &[HashSet<usize>], alive: &[bool]) -> Vec<usize> {
            let n = adj.len();
            let mut indeg = vec![0usize; n];
            for (j, v) in adj.iter().enumerate() {
                if alive[j] {
                    for &k in v {
                        indeg[k] += 1;
                    }
                }
            }
            let mut ready: std::collections::BTreeSet<usize> = (0..n).filter(|&i| alive[i] && indeg[i] == 0).collect();
            let mut order = Vec::with_capacity(n);
            while let Some(&i) = ready.iter().next() {
                ready.remove(&i);
                order.push(i);
                for &k in &adj[i] {
                    indeg[k] -= 1;
                    if indeg[k] == 0 && alive[k] {
                        ready.insert(k);
                    }
                }
            }
            order
        }
        // pass 1: required edges only decide who fails (cycle members and their dependents)
        let all = vec![true; n];
        let ok_order = kahn(&adj, &all);
        let mut alive = vec![false; n];
        for &i in &ok_order {
            alive[i] = true;
        }
        let stuck: Vec<usize> = (0..n).filter(|&i| !alive[i]).collect();
        // pass 2: add optional edges between surviving plugins when they don't close a cycle
        fn reaches(adj: &[HashSet<usize>], from: usize, to: usize) -> bool {
            let mut stack = vec![from];
            let mut seen = HashSet::new();
            while let Some(x) = stack.pop() {
                if x == to {
                    return true;
                }
                if seen.insert(x) {
                    stack.extend(adj[x].iter().copied());
                }
            }
            false
        }
        for (i, d) in defs.iter().enumerate() {
            if !alive[i] {
                continue;
            }
            for s in &d.optional {
                for j in providers(s, i) {
                    if alive[j] && !adj[j].contains(&i) && !reaches(&adj, i, j) {
                        adj[j].insert(i);
                    }
                }
            }
        }
        let order = kahn(&adj, &alive);
        let names: Vec<&str> = stuck.iter().map(|&i| defs[i].name.as_str()).collect();
        let failed = stuck
            .iter()
            .map(|&i| (i, format!("circular plugin dependency (involving {})", names.join(", "))))
            .collect();
        (order, failed)
    }

    /// Strict variant: any cycle is an error.
    pub fn resolve(defs: &[PluginDef]) -> anyhow::Result<Vec<usize>> {
        let (order, failed) = Self::resolve_partial(defs);
        if let Some((_, e)) = failed.first() {
            anyhow::bail!("{e}");
        }
        Ok(order)
    }

    /// Apply all definitions in dependency order. Failures are recorded, never fatal.
    pub async fn start(&self) -> anyhow::Result<()> {
        let defs = self.st().defs.clone();
        let (order, failed) = Self::resolve_partial(&defs);
        for (i, e) in failed {
            let msg = format!("plugin {} not started: {e}", defs[i].name);
            tracing::warn!("{msg}");
            self.st().problems.push(msg);
        }
        for i in order {
            let d = defs[i].clone();
            if let Err(e) = self.apply(&d).await {
                let msg = format!("plugin {} failed: {e}", d.name);
                tracing::warn!("{msg}");
                self.st().problems.push(msg);
            }
        }
        Ok(())
    }

    fn service_available(&self, name: &str) -> bool {
        self.st().services.get(name).map(|v| !v.is_empty()).unwrap_or(false)
    }

    fn plugin_config(&self, d: &PluginDef) -> mlua::Result<Table> {
        let lua = self.lua();
        let defaults: Value = d.table.get("config")?;
        let user = self.config().get("plugins").and_then(|p| p.get(&d.name)).cloned();
        let mut merged = match &defaults {
            Value::Table(_) => mare_shared::lua::config_to_json(lua, defaults.clone())?,
            _ => serde_json::Value::Object(Default::default()),
        };
        if let Some(u) = user {
            merge_json(&mut merged, u);
        }
        match mare_shared::lua::config_to_lua(lua, &merged)? {
            Value::Table(t) => Ok(t),
            _ => lua.create_table(),
        }
    }

    pub async fn apply(&self, d: &PluginDef) -> anyhow::Result<()> {
        if self.st().active.contains_key(&d.name) {
            return Ok(());
        }
        for s in &d.inject {
            if !self.service_available(s) {
                anyhow::bail!("required service `{s}` is not available");
            }
        }
        let cfg = self.plugin_config(d)?;
        let id = {
            let mut st = self.st();
            let id = st.next_id;
            st.next_id += 1;
            let index = st.defs.iter().position(|x| x.name == d.name).unwrap_or(usize::MAX);
            st.ctxs.insert(
                id,
                CtxState {
                    rank: (d.source.origin as u8, index),
                    plugin: d.name.clone(),
                    disposers: vec![],
                    tasks: vec![],
                    disposed: false,
                    config: Some(cfg.clone()),
                },
            );
            st.active.insert(d.name.clone(), id);
            st.order.push(d.name.clone());
            id
        };
        self.add_module_dir(d);
        let ctx = self.lua().create_userdata(Ctx { id, kernel: self.weak() })?;
        let apply: Option<Function> = d.table.get("apply")?;
        let t0 = std::time::Instant::now();
        let res = match apply {
            Some(apply) => apply.call_async::<()>((ctx, cfg)).await,
            None => Ok(()),
        };
        let took = t0.elapsed();
        mare_shared::profile::record(&format!("plugin {} ({})", d.name, d.source.origin.as_str()), took);
        if took > std::time::Duration::from_millis(5) {
            tracing::warn!("plugin {} took {:.1}ms to load (budget 5ms)", d.name, took.as_secs_f64() * 1000.0);
        }
        if let Err(e) = res {
            self.dispose_ctx(id).await;
            return Err(anyhow::anyhow!("{e}"));
        }
        Ok(())
    }

    /// Names of active plugins that (transitively) depend on `name`.
    fn dependents(&self, name: &str) -> Vec<String> {
        let st = self.st();
        let defs = &st.defs;
        let mut out: Vec<String> = vec![];
        let mut frontier = vec![name.to_string()];
        while let Some(cur) = frontier.pop() {
            let Some(cd) = defs.iter().find(|d| d.name == cur) else { continue };
            for d in defs {
                if d.name == cur || out.contains(&d.name) || d.name == name {
                    continue;
                }
                if d.inject.iter().chain(d.optional.iter()).any(|s| cd.provide.contains(s)) {
                    out.push(d.name.clone());
                    frontier.push(d.name.clone());
                }
            }
        }
        out
    }

    pub async fn dispose_plugin(&self, name: &str) {
        let id = self.st().active.get(name).copied();
        if let Some(id) = id {
            self.dispose_ctx(id).await;
        }
    }

    pub async fn dispose_ctx(&self, id: u64) {
        // A reload caller can be cancelled while a Lua disposal hook yields. Run cleanup in a
        // detached local task and let a retry join it instead of treating a half-disposed context
        // as active or ready. The reload failure marker remains set until the retry completes.
        let mut done = {
            let mut disposals = self.0.disposals.lock().unwrap();
            if let Some(done) = disposals.get(&id) {
                done.clone()
            } else {
                let (send, recv) = tokio::sync::watch::channel(false);
                disposals.insert(id, recv.clone());
                let kernel = self.clone();
                tokio::task::spawn_local(async move {
                    struct Finished {
                        kernel: Kernel,
                        id: u64,
                        send: tokio::sync::watch::Sender<bool>,
                    }
                    impl Drop for Finished {
                        fn drop(&mut self) {
                            self.send.send_replace(true);
                            self.kernel.0.disposals.lock().unwrap().remove(&self.id);
                        }
                    }
                    let _finished = Finished { kernel: kernel.clone(), id, send };
                    kernel.dispose_ctx_inner(id).await;
                });
                recv
            }
        };
        let _ = done.wait_for(|finished| *finished).await;
    }

    async fn dispose_ctx_inner(&self, id: u64) {
        let (disposers, tasks, plugin) = {
            let mut st = self.st();
            let Some(c) = st.ctxs.get_mut(&id) else { return };
            if c.disposed {
                return;
            }
            c.disposed = true;
            let d = std::mem::take(&mut c.disposers);
            let t = std::mem::take(&mut c.tasks);
            (d, t, c.plugin.clone())
        };
        for f in disposers.into_iter().rev() {
            if let Err(e) = f.call_async::<()>(()).await {
                self.notify_error(&plugin, "dispose hook", &e.to_string());
            }
        }
        for t in tasks {
            t.abort();
        }
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            v.retain(|l| l.ctx != id);
        }
        for v in st.services.values_mut() {
            v.retain(|s| s.ctx != id);
        }
        st.ctxs.remove(&id);
        let unload = st.active.get(&plugin) == Some(&id);
        drop(st);
        if unload {
            self.unload_modules(&plugin);
        }
        let mut st = self.st();
        if st.active.get(&plugin) == Some(&id) {
            st.active.remove(&plugin);
            st.order.retain(|n| n != &plugin);
        }
    }

    /// Dispose everything in reverse activation order.
    pub async fn shutdown(&self) {
        let order = self.st().order.clone();
        for name in order.iter().rev() {
            self.dispose_plugin(name).await;
        }
    }

    /// Reload one plugin (and its dependents) or everything. Re-reads sources from disk.
    /// Resolves once no reload is in progress (tool calls arriving during a reload run after it).
    pub async fn reload_barrier(&self) {
        let mut rx = self.0.reloading.subscribe();
        let _ = rx.wait_for(|n| *n == 0).await;
    }

    /// Hot reload (SPEC §3.6 part 5), in two steps:
    /// 1. **prepare** — load and validate every target's new definition while the old ones keep
    ///    running. If a requested plugin's new definition fails (load error, missing provider,
    ///    dependency cycle), nothing is changed and the error is returned; in a full reload a
    ///    plugin whose new definition fails simply keeps running on its old one.
    /// 2. **switch** — dispose the targets (cancelling their tasks and tool calls) in reverse
    ///    activation order, apply the new definitions in dependency order; a plugin whose new
    ///    `apply` fails gets its old definition re-applied as a fresh instance, best effort (its
    ///    runtime state and external side effects are not restored). One failure doesn't stop
    ///    the rest. Tool calls arriving meanwhile wait ([`Self::reload_barrier`]).
    pub async fn reload(&self, name: Option<&str>) -> anyhow::Result<Vec<String>> {
        Ok(self.reload_report(name).await?.applied)
    }

    /// Reload while also returning failures which were recovered on a best-effort basis.
    pub async fn reload_report(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        let _gate = self
            .0
            .reload_gate
            .try_lock()
            .map_err(|_| anyhow::anyhow!("reload or model request already in progress; retry afterwards"))?;
        self.reload_report_in_host_transaction(name).await
    }

    /// The host owns `reload_gate` across its wider configuration transaction.
    pub fn reload_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.0.reload_gate.clone()
    }

    pub fn reload_generation(&self) -> u64 {
        self.0.reload_generation.load(Ordering::Relaxed)
    }

    /// Targets of a reload that is running or was interrupted (its future dropped mid-way, so
    /// old and new state may be mixed); recovery requires another reload. A reload that ran to
    /// the end clears its target whatever failed: a plugin it couldn't start is simply not
    /// active, and the host decides whether that blocks requests (SPEC §3.3, §3.6 part five).
    pub fn reload_incomplete(&self) -> Vec<String> {
        self.0.reload_incomplete.lock().unwrap().iter().cloned().collect()
    }

    /// Caller must hold `reload_gate`; used to include plugin reload in the host transaction.
    pub async fn reload_report_in_host_transaction(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        if let Some(n) = name
            && !self.st().defs.iter().any(|d| d.name == n)
        {
            anyhow::bail!("unknown plugin `{n}`");
        }
        let target = name.unwrap_or("<all>").to_string();
        self.0.reload_incomplete.lock().unwrap().insert(target.clone());
        self.0.reload_generation.fetch_add(1, Ordering::Relaxed);
        self.0.reloading.send_modify(|n| *n += 1);
        struct Done<'a>(&'a tokio::sync::watch::Sender<u32>);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.send_modify(|n| *n = n.saturating_sub(1));
            }
        }
        let _done = Done(&self.0.reloading);
        let result = self.reload_inner(name).await;
        {
            let mut incomplete = self.0.reload_incomplete.lock().unwrap();
            if name.is_none() {
                incomplete.clear();
            } else {
                incomplete.remove(&target);
            }
        }
        result
    }

    async fn reload_inner(&self, name: Option<&str>) -> anyhow::Result<ReloadReport> {
        let mut failures = Vec::new();
        let mut targets: Vec<String> = match name {
            None => self.st().defs.iter().map(|d| d.name.clone()).collect(),
            Some(n) => {
                if !self.st().defs.iter().any(|d| d.name == n) {
                    anyhow::bail!("unknown plugin `{n}`");
                }
                let mut v = vec![n.to_string()];
                v.extend(self.dependents(n));
                v
            }
        };
        // 1. prepare: new definitions are loaded and validated before anything is disposed
        let defs = self.st().defs.clone();
        let old_defs: HashMap<String, PluginDef> = defs.iter().map(|d| (d.name.clone(), d.clone())).collect();
        let mut new_defs: Vec<PluginDef> = Vec::with_capacity(defs.len());
        let mut kept: Vec<String> = vec![];
        for d in &defs {
            if !targets.contains(&d.name) {
                new_defs.push(d.clone());
                continue;
            }
            match self.load_def(&d.source).and_then(|nd| {
                if nd.name != d.name {
                    anyhow::bail!("plugin {} renamed itself to `{}` on reload", d.name, nd.name);
                }
                if let Value::Function(_) | Value::Nil = nd.table.get::<Value>("apply")? {
                    Ok(nd)
                } else {
                    anyhow::bail!("plugin {}: `apply` must be a function", d.name)
                }
            }) {
                Ok(nd) => new_defs.push(nd),
                Err(e) => {
                    if name == Some(d.name.as_str()) {
                        // the requested plugin can't be prepared: leave everything as it is
                        anyhow::bail!("reload of {} aborted, nothing changed: {e}", d.name);
                    }
                    let message = format!("{e} (keeping the running definition)");
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    kept.push(d.name.clone());
                    new_defs.push(d.clone());
                }
            }
        }
        let (mut order, mut failed) = Self::resolve_partial(&new_defs);
        if let Some(n) = name
            && let Some((_, e)) = failed.iter().find(|(i, _)| new_defs[*i].name == n)
        {
            anyhow::bail!("reload of {n} aborted, nothing changed: {e}");
        }
        if name.is_none() && !failed.is_empty() {
            // a full reload never drops a plugin whose new definition can't be resolved: it goes
            // back to its old definition (SPEC §3.6 part five, items 1 and 4)
            let mut swapped = false;
            for (i, e) in &failed {
                let n = new_defs[*i].name.clone();
                if let Some(old) = old_defs.get(&n)
                    && old.table.to_pointer() != new_defs[*i].table.to_pointer()
                {
                    let message = format!("plugin {n}: new definition can't start ({e}); keeping the running one");
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    new_defs[*i] = old.clone();
                    kept.push(n);
                    swapped = true;
                }
            }
            if swapped {
                (order, failed) = Self::resolve_partial(&new_defs);
            }
            // still unresolvable (with the old definition too): whatever runs keeps running
            let active = self.st().active.clone();
            for (i, _) in &failed {
                if active.contains_key(&new_defs[*i].name) {
                    kept.push(new_defs[*i].name.clone());
                }
            }
        }
        // plugins whose new definition failed to prepare keep running untouched
        targets.retain(|t| !kept.contains(t));
        for (i, e) in &failed {
            let message = format!("plugin {} not started: {e}", new_defs[*i].name);
            self.st().problems.push(message.clone());
            failures.push(message);
        }

        // 2. switch: dispose the targets, then apply the prepared definitions in order
        let active_order = self.st().order.clone();
        for n in active_order.iter().rev() {
            if targets.contains(n) {
                self.dispose_plugin(n).await;
            }
        }
        self.st().defs = new_defs.clone();
        let mut applied = vec![];
        for i in order {
            let d = &new_defs[i];
            if !targets.contains(&d.name) {
                continue;
            }
            match self.apply(d).await {
                Ok(()) => applied.push(d.name.clone()),
                Err(e) => {
                    let message = format!("plugin {} failed: {e}", d.name);
                    self.st().problems.push(message.clone());
                    failures.push(message);
                    // best effort: the old definition as a fresh instance (no state restored)
                    if let Some(old) = old_defs.get(&d.name)
                        && old.table.to_pointer() != d.table.to_pointer()
                    {
                        self.dispose_plugin(&d.name).await;
                        match self.apply(old).await {
                            Ok(()) => {
                                if let Some(slot) = self.st().defs.iter_mut().find(|x| x.name == d.name) {
                                    *slot = old.clone();
                                }
                                self.st()
                                    .problems
                                    .push(format!("plugin {} re-enabled on its previous definition", d.name));
                                applied.push(d.name.clone());
                            }
                            Err(e) => {
                                let message = format!("plugin {} could not be re-enabled: {e}", d.name);
                                self.st().problems.push(message.clone());
                                failures.push(message);
                            }
                        }
                    }
                }
            }
        }
        self.emit("kernel/reloaded", MultiValue::new()).await;
        Ok(ReloadReport { applied, failures })
    }

    // ------------------------------------------------------------------
    // services
    // ------------------------------------------------------------------

    /// Register a service. The stack is ordered by origin priority (builtin < package < user <
    /// project, then load order) — not by apply order — so a user override always wins, even
    /// when the builtin it shadows is applied later or reloaded.
    pub fn provide(&self, ctx: u64, name: &str, value: Value) -> mlua::Result<()> {
        let mut st = self.st();
        let (rank, plugin) = match st.ctxs.get(&ctx) {
            Some(c) if !c.disposed => (c.rank, c.plugin.clone()),
            _ => return Err(mlua::Error::runtime("ctx is disposed")),
        };
        if plugin != "<root>"
            && let Some(d) = st.defs.iter().find(|d| d.name == plugin)
            && !d.provide.iter().any(|p| p == name)
        {
            return Err(mlua::Error::runtime(format!(
                "plugin `{plugin}` provides `{name}` but does not declare it in `provide`"
            )));
        }
        let v = st.services.entry(name.to_string()).or_default();
        let pos = v.iter().position(|e| e.rank > rank).unwrap_or(v.len());
        v.insert(pos, ServiceEntry { ctx, rank, value });
        Ok(())
    }

    fn ctx_live(&self, ctx: u64) -> mlua::Result<()> {
        match self.st().ctxs.get(&ctx) {
            Some(c) if !c.disposed => Ok(()),
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    pub fn service(&self, name: &str) -> Option<Value> {
        self.st().services.get(name).and_then(|v| v.last()).map(|e| e.value.clone())
    }

    /// The currently selected service provider, for diagnostics. This identifies who supplied
    /// the service; it does not assert that the provider enforces a particular policy.
    pub fn service_provider(&self, name: &str) -> Option<(String, Origin)> {
        let st = self.st();
        let service = st.services.get(name)?.last()?;
        let ctx = st.ctxs.get(&service.ctx)?;
        let def = st.defs.iter().find(|def| def.name == ctx.plugin)?;
        Some((ctx.plugin.clone(), def.source.origin))
    }

    /// Service proxy bound to a caller ctx (methods receive `(impl, caller, ...)`).
    /// The proxy resolves the provider on every access and call, so it keeps working across
    /// provider changes and falls back to the next provider when the current one is disposed.
    pub fn service_proxy(&self, name: &str, caller: Value) -> mlua::Result<Value> {
        match self.service(name) {
            Some(_) => self.0.make_proxy.call((name, caller)),
            None => Ok(Value::Nil),
        }
    }

    // ------------------------------------------------------------------
    // events
    // ------------------------------------------------------------------

    pub fn on(&self, ctx: u64, event: &str, func: Function, priority: i64) -> mlua::Result<u64> {
        self.on_with(ctx, event, func, priority, None)
    }

    /// `on` with a policy timeout (SPEC §3.6: a policy listener that doesn't answer in time
    /// denies).
    pub fn on_with(
        &self,
        ctx: u64,
        event: &str,
        func: Function,
        priority: i64,
        timeout: Option<std::time::Duration>,
    ) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let mut st = self.st();
        let id = st.next_id;
        st.next_id += 1;
        let v = st.listeners.entry(event.to_string()).or_default();
        v.push(Listener { id, ctx, priority, func, timeout, slot: None, once: false });
        // higher priority first; stable for equal priorities (registration order)
        v.sort_by_key(|l| std::cmp::Reverse(l.priority));
        Ok(id)
    }

    /// Put a listener in a policy decision slot (first registered listener of a slot decides).
    pub fn set_listener_slot(&self, id: u64, slot: &str) {
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            if let Some(l) = v.iter_mut().find(|l| l.id == id) {
                l.slot = Some(slot.to_string());
            }
        }
    }

    /// Make a listener fire once (it is removed before its first call).
    pub fn set_listener_once(&self, id: u64) {
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            if let Some(l) = v.iter_mut().find(|l| l.id == id) {
                l.once = true;
            }
        }
    }

    /// Before calling a listener: a `once` listener is removed, so it never runs twice even
    /// when its call re-enters the same event.
    fn consume(&self, event: &str, id: u64) {
        let mut st = self.st();
        if let Some(v) = st.listeners.get_mut(event)
            && v.iter().any(|l| l.id == id && l.once)
        {
            v.retain(|l| l.id != id);
        }
    }

    /// Listener ids that lose their decision slot to an earlier registered listener.
    fn slot_losers(&self, event: &str) -> HashSet<u64> {
        let st = self.st();
        let mut first: HashMap<&str, u64> = HashMap::new();
        let Some(v) = st.listeners.get(event) else { return HashSet::new() };
        for l in v {
            if let Some(s) = &l.slot {
                let e = first.entry(s.as_str()).or_insert(l.id);
                *e = (*e).min(l.id);
            }
        }
        v.iter().filter(|l| l.slot.as_deref().is_some_and(|s| first[s] != l.id)).map(|l| l.id).collect()
    }

    pub fn off(&self, id: u64) {
        let mut st = self.st();
        for v in st.listeners.values_mut() {
            v.retain(|l| l.id != id);
        }
    }

    /// Snapshot of listeners (id, fn, plugin). Dispatch re-checks `alive(id)` before each call
    /// so listeners removed mid-dispatch are skipped (Cordis events.ts).
    fn listeners(&self, event: &str) -> Vec<(u64, Function, String)> {
        let st = self.st();
        st.listeners
            .get(event)
            .map(|v| {
                v.iter()
                    .map(|l| (l.id, l.func.clone(), st.ctxs.get(&l.ctx).map(|c| c.plugin.clone()).unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn listener_timeout(&self, event: &str, id: u64) -> Option<std::time::Duration> {
        self.st().listeners.get(event).and_then(|v| v.iter().find(|l| l.id == id)).and_then(|l| l.timeout)
    }

    fn alive(&self, event: &str, id: u64) -> bool {
        self.st().listeners.get(event).is_some_and(|v| v.iter().any(|l| l.id == id))
    }

    pub fn listener_count(&self, event: &str) -> usize {
        self.st().listeners.get(event).map(|v| v.len()).unwrap_or(0)
    }

    fn tap_payload(&self, args: &MultiValue) -> Option<(Vec<Tap>, serde_json::Value)> {
        let taps = {
            let st = self.st();
            if st.taps.is_empty() {
                return None;
            }
            st.taps.clone()
        };
        let payload = match args.iter().next() {
            Some(v) => lua_to_json(self.lua(), v.clone()).unwrap_or(serde_json::Value::Null),
            None => serde_json::Value::Null,
        };
        Some((taps, payload))
    }

    /// Before an event goes into a tap that dropped some: one `kernel/tap-dropped {count}`.
    fn flush_dropped(t: &Tap) {
        use std::sync::atomic::Ordering;
        let n = t.dropped.swap(0, Ordering::Relaxed);
        if n > 0 {
            let ev = TapEvent { name: "kernel/tap-dropped".into(), payload: serde_json::json!({ "count": n }) };
            if t.tx.try_send(ev).is_err() {
                t.dropped.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    /// Deliver to the taps without waiting: a full tap drops the event (counted, coalesced).
    fn tap(&self, event: &str, args: &MultiValue) {
        use std::sync::atomic::Ordering;
        let Some((taps, payload)) = self.tap_payload(args) else { return };
        let mut dead = false;
        for t in &taps {
            Self::flush_dropped(t);
            match t.tx.try_send(TapEvent { name: event.to_string(), payload: payload.clone() }) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    t.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => dead = true,
            }
        }
        if dead {
            self.st().taps.retain(|t| !t.tx.is_closed());
        }
    }

    /// Deliver a must-deliver event: a full tap makes the producer wait (bounded by
    /// [`TAP_BLOCK_LIMIT`], then the event is dropped and counted).
    async fn tap_wait(&self, event: &str, args: &MultiValue) {
        use std::sync::atomic::Ordering;
        let Some((taps, payload)) = self.tap_payload(args) else { return };
        let mut dead = false;
        for t in &taps {
            Self::flush_dropped(t);
            let ev = TapEvent { name: event.to_string(), payload: payload.clone() };
            match tokio::time::timeout(TAP_BLOCK_LIMIT, t.tx.send(ev)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => dead = true,
                Err(_) => {
                    tracing::warn!("event tap full for {}s: `{event}` dropped", TAP_BLOCK_LIMIT.as_secs());
                    t.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if dead {
            self.st().taps.retain(|t| !t.tx.is_closed());
        }
    }

    async fn tap_event(&self, event: &str, args: &MultiValue) {
        if must_deliver(event) { self.tap_wait(event, args).await } else { self.tap(event, args) }
    }

    fn report(&self, event: &str, plugin: &str, e: &mlua::Error) {
        let msg = format!("[{plugin}] listener for `{event}` failed: {e}");
        if !self.count_handler_error(plugin, &format!("listener for `{event}`"), &e.to_string()) {
            tracing::debug!("{msg}");
            return;
        }
        tracing::warn!("{msg}");
        // a callback aborted by the watchdog marks its plugin as errored (shown by /status,
        // doctor and the UI's kernel/error notice)
        if e.to_string().contains("watchdog:") {
            self.st().problems.push(format!("plugin {plugin} errored: aborted by the watchdog in `{event}`"));
        }
        if event != "kernel/error" {
            let lua = self.lua();
            if let Ok(t) = lua.create_table() {
                let _ = t.set("message", msg.clone());
                let _ = t.set("plugin", plugin);
                let _ = t.set("event", event);
                let k = self.clone();
                // fire and forget to avoid recursion depth issues
                tokio::task::spawn_local(async move {
                    k.emit("kernel/error", MultiValue::from_vec(vec![Value::Table(t)])).await;
                });
            }
        }
    }

    /// A failure outside an event callback (a background task, a timer, a dispose hook): logged
    /// and shown in the UI through `kernel/error` (SPEC §3.2 错误隔离).
    pub fn notify_error(&self, plugin: &str, what: &str, err: &str) {
        let msg = format!("[{plugin}] {what} failed: {err}");
        if !self.count_handler_error(plugin, what, err) {
            tracing::debug!("{msg}");
            return;
        }
        tracing::warn!("{msg}");
        if err.contains("watchdog:") {
            self.st().problems.push(format!("plugin {plugin} errored: aborted by the watchdog in a {what}"));
        }
        let Ok(t) = self.lua().create_table() else { return };
        let _ = t.set("message", msg);
        let _ = t.set("plugin", plugin);
        let _ = t.set("event", what);
        let k = self.clone();
        tokio::task::spawn_local(async move {
            k.emit("kernel/error", MultiValue::from_vec(vec![Value::Table(t)])).await;
        });
    }

    /// Notify every listener in order; return values are ignored.
    pub async fn emit(&self, event: &str, args: MultiValue) {
        record_event(event);
        self.tap_event(event, &args).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let (r, busy) = timed(f.call_async::<()>(args.clone())).await;
            if let Err(e) = r {
                self.report(event, &plugin, &e);
            }
            slow_callback(event, &plugin, busy);
        }
    }

    /// Like `emit`, but stop and return an error when a listener fails. Use this for preparation
    /// whose failure must prevent the caller from proceeding (ordinary notifications remain best
    /// effort). Listener order and once/disposal semantics match `emit`.
    pub async fn emit_checked(&self, event: &str, args: MultiValue) -> mlua::Result<()> {
        record_event(event);
        self.tap_event(event, &args).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let call = f.call_async::<()>(args.clone());
            let checked = async {
                match self.listener_timeout(event, id) {
                    Some(duration) => match tokio::time::timeout(duration, call).await {
                        Ok(result) => result,
                        Err(_) => Err(mlua::Error::runtime(format!("timed out after {}ms", duration.as_millis()))),
                    },
                    None => call.await,
                }
            };
            let (result, busy) = timed(checked).await;
            slow_callback(event, &plugin, busy);
            if let Err(error) = result {
                self.report(event, &plugin, &error);
                return Err(mlua::Error::runtime(format!("{event} listener {plugin} failed: {error}")));
            }
        }
        Ok(())
    }

    /// First listener returning a non-nil value wins.
    pub async fn bail(&self, event: &str, args: MultiValue) -> Value {
        record_event(event);
        self.tap_event(event, &args).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let (r, busy) = timed(f.call_async::<Value>(args.clone())).await;
            slow_callback(event, &plugin, busy);
            match r {
                Ok(Value::Nil) => {}
                Ok(v) => return v,
                Err(e) => self.report(event, &plugin, &e),
            }
        }
        Value::Nil
    }

    /// Security dispatch (SPEC §3.2 `policy`, §3.6 part three). Rules (oh-my-pi `runner.ts`,
    /// Codex `permission_request.rs`, pi `tool_call`):
    /// * listeners run in order (priority, then registration); the **first `deny` stops** the
    ///   dispatch and is final; otherwise the result folds `ask` > `allow`;
    /// * an error, timeout (`on(..., {timeout_ms})`), cancellation or invalid vote is a `deny`;
    /// * a vote is `nil` (no objection), `"allow"`, `"deny"`, `"ask"`, or a table with exactly
    ///   these fields ([`parse_vote`], Cursor-style strict validation — unknown decisions or
    ///   fields make the vote invalid): `decision` (required) · `reason` · `grant` (with allow:
    ///   `"allow"|"allow_session"|"allow_amend"`, SPEC §3.6 approval decisions) · `abort` (with
    ///   deny: end the turn) · `unavailable` (with deny: nobody could answer) · `amendment` ·
    ///   `sandbox`. Votes never rewrite: arguments are frozen before voting (an `arguments`
    ///   field is an invalid vote, i.e. deny) — rewriting happens earlier in [`Kernel::rewrite`];
    /// * stateful checks occupy one decision slot (`{slot = name}`): only the first registered
    ///   listener of a slot runs (dsh `fs-observation-policy`).
    ///
    /// Returns `{decision, reason?, reasons, grant?, abort?, unavailable?, amendment?, sandbox?,
    /// block?}` (`block` = the deny reason, for older callers).
    pub async fn policy(&self, event: &str, args: MultiValue) -> mlua::Result<Table> {
        record_event(event);
        // a security vote is never dropped from a tap: the producer waits for room
        self.tap_wait(event, &args).await;
        let lua = self.lua().clone();
        let args: Vec<Value> = args.into_vec();
        let mut decision = "allow";
        let mut reason: Option<String> = None;
        let grank = |g: &str| match g {
            "allow_amend" => 2,
            "allow_session" => 1,
            _ => 0,
        };
        let mut grant = "allow";
        let mut abort = false;
        let mut unavailable = false;
        let mut amendment = Value::Nil;
        // an `ask` vote may propose an amendment (a rule the approval dialog can offer to keep)
        let mut ask_amendment = Value::Nil;
        // a vote may carry a per-call sandbox (e.g. an approved escalation); the last one wins
        let mut sandbox = Value::Nil;
        let reasons = lua.create_table()?;
        let losers = self.slot_losers(event);
        for (id, f, plugin) in self.listeners(event) {
            if losers.contains(&id) || !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let call = f.call_async::<Value>(MultiValue::from_vec(args.clone()));
            let r = match self.listener_timeout(event, id) {
                Some(d) => match tokio::time::timeout(d, call).await {
                    Ok(r) => r,
                    Err(_) => Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis()))),
                },
                None => call.await,
            };
            let vote = match r {
                Ok(v) => parse_vote(&v)
                    .unwrap_or_else(|why| Vote::deny(format!("invalid policy result from {plugin}: {why}"))),
                Err(e) => {
                    self.report(event, &plugin, &e);
                    Vote::deny(format!("policy check by {plugin} failed: {e}"))
                }
            };
            if vote.decision != "allow" || vote.reason.is_some() {
                let e = lua.create_table()?;
                e.set("plugin", plugin.clone())?;
                e.set("decision", vote.decision)?;
                e.set("reason", vote.reason.clone())?;
                reasons.push(e)?;
            }
            if vote.decision == "deny" {
                // the first deny is final: later listeners can't turn it into an allow
                decision = "deny";
                reason = vote.reason;
                abort = vote.abort;
                unavailable = vote.unavailable;
                break;
            }
            if let Some(sb) = vote.sandbox {
                sandbox = sb;
            }
            match vote.decision {
                "ask" => {
                    if decision == "allow" {
                        decision = "ask";
                        reason = vote.reason;
                    } else if reason.is_none() {
                        reason = vote.reason;
                    }
                    if ask_amendment.is_nil()
                        && let Some(a) = vote.amendment
                    {
                        ask_amendment = a;
                    }
                }
                _ => {
                    if grank(vote.grant) > grank(grant) {
                        grant = vote.grant;
                        if let Some(a) = vote.amendment {
                            amendment = a;
                        }
                    }
                    if decision == "allow" && reason.is_none() {
                        reason = vote.reason;
                    }
                }
            }
        }
        let out = lua.create_table()?;
        out.set("decision", decision)?;
        out.set("reason", reason.clone())?;
        out.set("reasons", reasons)?;
        match decision {
            "deny" => {
                if abort {
                    out.set("abort", true)?;
                }
                if unavailable {
                    out.set("unavailable", true)?;
                }
                out.set("block", reason.unwrap_or_else(|| "denied by policy".into()))?;
            }
            d => {
                out.set("sandbox", sandbox)?;
                if d == "allow" {
                    out.set("grant", grant)?;
                    out.set("amendment", amendment)?;
                } else {
                    out.set("amendment", ask_amendment)?;
                }
            }
        }
        Ok(out)
    }

    /// Strict rewrite chain (`tool/rewrite`, SPEC §3.2; Codex hook_runtime → exec_policy order):
    /// listeners run in order (priority, then registration); each gets a copy of the call with
    /// the arguments so far and returns `nil` (keep) or a table of new arguments, which the next
    /// listener sees. An error, timeout or non-table result fails the whole rewrite (`Err`,
    /// the caller refuses the call) — a broken rewriter must not silently let the original run.
    pub async fn rewrite(&self, event: &str, call: Table) -> mlua::Result<std::result::Result<Value, String>> {
        record_event(event);
        let lua = self.lua().clone();
        let mut args: Value = call.get("arguments")?;
        let mut tapped = MultiValue::new();
        tapped.push_back(Value::Table(call.clone()));
        self.tap_wait(event, &tapped).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let copy = lua.create_table()?;
            for pair in call.pairs::<Value, Value>() {
                let (k, v) = pair?;
                copy.raw_set(k, v)?;
            }
            copy.raw_set("arguments", args.clone())?;
            let fut = f.call_async::<Value>(copy);
            let r = match self.listener_timeout(event, id) {
                Some(d) => match tokio::time::timeout(d, fut).await {
                    Ok(r) => r,
                    Err(_) => Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis()))),
                },
                None => fut.await,
            };
            match r {
                Ok(Value::Nil) => {}
                Ok(t @ Value::Table(_)) => args = t,
                Ok(other) => {
                    return Ok(Err(format!(
                        "rewrite by {plugin} returned a {} (nil or an arguments table)",
                        other.type_name()
                    )));
                }
                Err(e) => {
                    self.report(event, &plugin, &e);
                    return Ok(Err(format!("rewrite by {plugin} failed: {e}")));
                }
            }
        }
        Ok(Ok(args))
    }

    /// Each listener receives the current value (plus extra args) and may return a replacement.
    pub async fn waterfall(&self, event: &str, mut value: Value, extra: MultiValue) -> Value {
        record_event(event);
        let mut tapped = MultiValue::new();
        tapped.push_back(value.clone());
        self.tap(event, &tapped);
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let mut args = MultiValue::new();
            args.push_back(value.clone());
            args.extend(extra.iter().cloned());
            let (r, busy) = timed(f.call_async::<Value>(args)).await;
            slow_callback(event, &plugin, busy);
            match r {
                Ok(Value::Nil) => {}
                Ok(v) => value = v,
                Err(e) => self.report(event, &plugin, &e),
            }
        }
        value
    }

    /// Convenience for Rust frontends: emit with a JSON payload.
    pub async fn emit_json(&self, event: &str, payload: serde_json::Value) {
        match json_to_lua(self.lua(), &payload) {
            Ok(v) => self.emit(event, MultiValue::from_vec(vec![v])).await,
            Err(e) => tracing::warn!("emit_json {event}: {e}"),
        }
    }

    pub async fn bail_json(&self, event: &str, payload: serde_json::Value) -> Option<serde_json::Value> {
        let v = json_to_lua(self.lua(), &payload).ok()?;
        match self.bail(event, MultiValue::from_vec(vec![v])).await {
            Value::Nil => None,
            v => lua_to_json(self.lua(), v).ok(),
        }
    }

    // ------------------------------------------------------------------
    // ctx resources
    // ------------------------------------------------------------------

    pub fn add_disposer(&self, ctx: u64, f: Function) -> mlua::Result<()> {
        match self.st().ctxs.get_mut(&ctx) {
            Some(c) if !c.disposed => {
                c.disposers.push(f);
                Ok(())
            }
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    pub fn add_task(&self, ctx: u64, h: AbortHandle) -> mlua::Result<()> {
        let mut st = self.st();
        match st.ctxs.get_mut(&ctx) {
            Some(c) if !c.disposed => {
                c.tasks.retain(|t| !t.is_finished());
                c.tasks.push(h);
                Ok(())
            }
            _ => {
                h.abort();
                Err(mlua::Error::runtime("ctx is disposed"))
            }
        }
    }

    pub fn ctx_plugin(&self, ctx: u64) -> Option<String> {
        self.st().ctxs.get(&ctx).map(|c| c.plugin.clone())
    }

    fn ctx_config(&self, ctx: u64) -> Option<Table> {
        self.st().ctxs.get(&ctx).and_then(|c| c.config.clone())
    }

    pub fn is_active(&self, name: &str) -> bool {
        self.st().active.contains_key(name)
    }

    /// Count of resources held by a ctx (listeners, services, disposers, live tasks) — for tests.
    pub fn resource_count(&self, plugin: &str) -> usize {
        let st = self.st();
        let Some(&id) = st.active.get(plugin) else {
            return 0;
        };
        let l: usize = st.listeners.values().map(|v| v.iter().filter(|x| x.ctx == id).count()).sum();
        let s: usize = st.services.values().map(|v| v.iter().filter(|x| x.ctx == id).count()).sum();
        let c = st.ctxs.get(&id).map(|c| c.disposers.len() + c.tasks.iter().filter(|t| !t.is_finished()).count());
        l + s + c.unwrap_or(0)
    }

    pub fn total_listeners(&self) -> usize {
        self.st().listeners.values().map(|v| v.len()).sum()
    }
}

// recent event names, for crash reports
static RECENT: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

/// SPEC §6.7 budget: one Lua callback may keep the loop thread busy for 2ms.
pub const SLOW_CALLBACK: std::time::Duration = std::time::Duration::from_millis(2);

/// SPEC §6.7: a single Lua callback over [`SLOW_CALLBACK`] is logged as a warning. `busy` is the
/// time the callback actually ran on the loop thread (the sum of its polls, see [`timed`]): a
/// listener awaiting a process, a timer or the network isn't slow, it just waits — counting wall
/// time would warn on every such await.
fn slow_callback(event: &str, plugin: &str, busy: std::time::Duration) {
    if busy > SLOW_CALLBACK {
        tracing::warn!("slow callback: [{plugin}] {event} ran {:.1}ms (budget 2ms)", busy.as_secs_f64() * 1000.0);
    }
}

/// Run `fut` and measure the time spent inside its polls (CPU time on the loop thread, awaits
/// excluded).
pub async fn timed<F: std::future::Future>(fut: F) -> (F::Output, std::time::Duration) {
    let mut fut = std::pin::pin!(fut);
    let mut busy = std::time::Duration::ZERO;
    let out = std::future::poll_fn(|cx| {
        let t0 = std::time::Instant::now();
        let r = fut.as_mut().poll(cx);
        busy += t0.elapsed();
        r
    })
    .await;
    (out, busy)
}

/// Compile a Lua file through the bytecode cache (Neovim `vim.loader` style): entries live in
/// ~/.cache/mare/luac keyed by path and are valid for the same mtime + size + mare version.
pub fn compile_cached(lua: &Lua, path: &std::path::Path, chunk_name: &str) -> anyhow::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let stamp = format!(
        "mare-luac {} {} {} {}\n",
        env!("CARGO_PKG_VERSION"),
        mtime.map(|d| d.as_nanos()).unwrap_or(0),
        meta.len(),
        path.to_string_lossy()
    );
    let cache = luac_dir().join(format!("{:016x}.luac", fnv(path.to_string_lossy().as_bytes())));
    if let Ok(data) = std::fs::read(&cache)
        && data.starts_with(stamp.as_bytes())
    {
        return Ok(data[stamp.len()..].to_vec());
    }
    let src = std::fs::read_to_string(path)?;
    let f = lua.load(&src).set_name(chunk_name).into_function().map_err(|e| anyhow::anyhow!("{e}"))?;
    let code = f.dump(false);
    if let Some(d) = cache.parent() {
        let _ = std::fs::create_dir_all(d);
        let mut out = stamp.into_bytes();
        out.extend_from_slice(&code);
        let _ = mare_shared::paths::write_atomic(&cache, &out, None);
    }
    Ok(code)
}

fn luac_dir() -> PathBuf {
    mare_shared::paths::cache_dir().join("luac")
}

/// `mare.loader.reset([path])` (Neovim `vim.loader.reset`): drop the bytecode cache, or the
/// entry of one source file. Returns how many entries were removed.
pub fn loader_reset(path: Option<&std::path::Path>) -> usize {
    let dir = luac_dir();
    if let Some(p) = path {
        let f = dir.join(format!("{:016x}.luac", fnv(p.to_string_lossy().as_bytes())));
        return usize::from(std::fs::remove_file(f).is_ok());
    }
    let mut n = 0;
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "luac") && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Drop cache entries that can't be used again: another mare version, or a source file that is
/// gone or changed (Neovim `vim.loader` keeps its cache from growing the same way). Returns how
/// many were removed.
pub fn loader_prune() -> usize {
    use std::io::BufRead;
    let mut n = 0;
    for e in std::fs::read_dir(luac_dir()).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "luac") {
            // a temporary file of an interrupted write — only an old one: a fresh temp file is
            // a write in progress (this process at startup, or another mare), and removing it
            // makes that write's rename fail
            let stale = || {
                e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(600))
            };
            if p.extension().is_some_and(|x| x.to_string_lossy().starts_with("tmp"))
                && stale()
                && std::fs::remove_file(&p).is_ok()
            {
                n += 1;
            }
            continue;
        }
        let mut line = String::new();
        let ok =
            std::fs::File::open(&p).ok().and_then(|f| std::io::BufReader::new(f).read_line(&mut line).ok()).is_some();
        let fresh = ok && {
            let mut it = line.trim_end_matches('\n').splitn(5, ' ');
            let (magic, ver, mtime, len, src) = (it.next(), it.next(), it.next(), it.next(), it.next());
            magic == Some("mare-luac")
                && ver == Some(env!("CARGO_PKG_VERSION"))
                && src.is_some_and(|src| {
                    std::fs::metadata(src).is_ok_and(|m| {
                        let mt = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        Some(mt.to_string().as_str()) == mtime && Some(m.len().to_string().as_str()) == len
                    })
                })
        };
        if !fresh && std::fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// [`loader_prune`] at most once a day (a `.pruned` stamp in the cache directory).
pub fn loader_prune_if_due() -> usize {
    let stamp = luac_dir().join(".pruned");
    let due = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age > std::time::Duration::from_secs(24 * 3600));
    if !due || !luac_dir().is_dir() {
        return 0;
    }
    let n = loader_prune();
    let _ = std::fs::write(&stamp, b"");
    n
}

fn fnv(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in b {
        h ^= *x as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn record_event(name: &str) {
    if let Ok(mut r) = RECENT.lock() {
        if r.len() >= 50 {
            r.pop_front();
        }
        r.push_back(name.to_string());
    }
}

/// The last ~50 kernel event names (oldest first).
pub fn recent_events() -> Vec<String> {
    RECENT.lock().map(|r| r.iter().cloned().collect()).unwrap_or_default()
}

fn merge_json(base: &mut serde_json::Value, other: serde_json::Value) {
    match (base, other) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) if bv.is_object() && v.is_object() => merge_json(bv, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

// ----------------------------------------------------------------------
// ctx userdata
// ----------------------------------------------------------------------

pub struct Ctx {
    pub id: u64,
    pub kernel: Weak<KernelInner>,
}

impl Ctx {
    fn k(&self) -> mlua::Result<Kernel> {
        Kernel::from_weak(&self.kernel).ok_or_else(|| mlua::Error::runtime("kernel is gone"))
    }
}

fn args_from(lua: &Lua, rest: MultiValue) -> MultiValue {
    let _ = lua;
    rest
}

impl UserData for Ctx {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // ctx:on(event, fn [, {priority = n}]) -> unsubscribe()
        // ctx:on(event, fn [, {priority = n, timeout_ms = n, slot = s, once = true}]) -> unsubscribe()
        // timeout_ms applies to policy / rewrite / checked dispatch: absent = the default
        // (`policy_timeout_ms`, 30 s), `0` or `false` = none (a listener that waits for a person)
        m.add_method("on", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
            let k = this.k()?;
            subscribe(lua, &k, this.id, &event, func, opts.as_ref(), false)
        });
        // ctx:once(event, fn [, opts]) -> unsubscribe(): the listener is removed before its first call
        m.add_method("once", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
            let k = this.k()?;
            subscribe(lua, &k, this.id, &event, func, opts.as_ref(), true)
        });
        // ctx:after(ms, fn) / ctx:every(ms, fn) -> task: timers owned by the plugin (cancelled on
        // dispose, Cordis `timer`); `every` stops when fn returns false; errors are shown in the UI
        m.add_method("after", |lua, this, (ms, f): (f64, Function)| timer(lua, this, ms, f, false));
        m.add_method("every", |lua, this, (ms, f): (f64, Function)| timer(lua, this, ms, f, true));
        m.add_async_method("emit", |lua, this, (event, rest): (String, MultiValue)| async move {
            let k = this.k()?;
            k.emit(&event, args_from(&lua, rest)).await;
            Ok(())
        });
        m.add_async_method("emit_checked", |lua, this, (event, rest): (String, MultiValue)| async move {
            this.k()?.emit_checked(&event, args_from(&lua, rest)).await
        });
        m.add_async_method("bail", |lua, this, (event, rest): (String, MultiValue)| async move {
            let k = this.k()?;
            Ok(k.bail(&event, args_from(&lua, rest)).await)
        });
        // ctx:reload_barrier(): wait until no plugin reload is in progress
        m.add_async_method("reload_barrier", |_, this, ()| async move {
            this.k()?.reload_barrier().await;
            Ok(())
        });
        m.add_method("has_listeners", |_, this, event: String| Ok(this.k()?.listener_count(&event) > 0));
        // ctx:policy(event, ...) -> {decision, reason, reasons} (fail-closed security dispatch)
        m.add_async_method("policy", |lua, this, (event, rest): (String, MultiValue)| async move {
            let k = this.k()?;
            k.policy(&event, args_from(&lua, rest)).await
        });
        // ctx:rewrite(event, call) -> arguments | nil, error (strict chain, see Kernel::rewrite)
        m.add_async_method("rewrite", |_, this, (event, call): (String, Table)| async move {
            let k = this.k()?;
            Ok(match k.rewrite(&event, call).await? {
                Ok(v) => (v, Value::Nil),
                Err(e) => (Value::Nil, Value::String(k.lua().create_string(&e)?)),
            })
        });
        m.add_async_method("waterfall", |_, this, (event, value, rest): (String, Value, MultiValue)| async move {
            let k = this.k()?;
            Ok(k.waterfall(&event, value, rest).await)
        });
        m.add_method("provide", |_, this, (name, value): (String, Value)| this.k()?.provide(this.id, &name, value));
        // ctx:inject(name) -> proxy | nil  (also available as ctx.<name>)
        m.add_function("inject", |_, (ud, name): (AnyUserData, String)| {
            let this = ud.borrow::<Self>()?;
            let k = this.k()?;
            drop(this);
            k.service_proxy(&name, Value::UserData(ud))
        });
        // raw service implementation (no caller binding)
        m.add_method("service", |_, this, name: String| Ok(this.k()?.service(&name)));
        m.add_method("on_dispose", |_, this, f: Function| this.k()?.add_disposer(this.id, f));
        // ctx:spawn(fn, ...) — background task cancelled when the plugin is disposed
        m.add_method("spawn", |lua, this, (f, args): (Function, MultiValue)| {
            let k = this.k()?;
            let plugin = k.ctx_plugin(this.id).unwrap_or_default();
            // a task spawned inside a tool call keeps its execution context (SPEC §3.6)
            let inherited = match mare_shared::exec_ctx::current(lua) {
                Some(_) => Some(mare_shared::exec_ctx::inherit_thread(lua, f.clone())?),
                None => None,
            };
            let w = k.weak();
            let h = tokio::task::spawn_local(async move {
                let r = match inherited {
                    Some(th) => match th.into_async::<()>(args) {
                        Ok(fut) => fut.await,
                        Err(e) => Err(e),
                    },
                    None => f.call_async::<()>(args).await,
                };
                if let Err(e) = r {
                    // SPEC §3.2: shown in the UI, not only logged
                    if let Some(k) = Kernel::from_weak(&w) {
                        k.notify_error(&plugin, "task", &e.to_string());
                    }
                }
            });
            k.add_task(this.id, h.abort_handle())?;
            mare_shared::lua::TaskHandle::wrap(lua, h)
        });
        m.add_method("log", |_, this, (level, msg): (String, String)| {
            let plugin = this.k()?.ctx_plugin(this.id).unwrap_or_default();
            match level.as_str() {
                "error" => tracing::error!(target: "plugin", "[{plugin}] {msg}"),
                "warn" => tracing::warn!(target: "plugin", "[{plugin}] {msg}"),
                "debug" => tracing::debug!(target: "plugin", "[{plugin}] {msg}"),
                _ => tracing::info!(target: "plugin", "[{plugin}] {msg}"),
            }
            Ok(())
        });
        m.add_async_method("reload", |_, this, name: Option<String>| async move {
            let k = this.k()?;
            // run detached: reloading may dispose the caller itself
            let h = tokio::task::spawn_local(async move { k.reload(name.as_deref()).await });
            match h.await {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) => Err(mlua::Error::runtime(e.to_string())),
                Err(e) => Err(mlua::Error::runtime(e.to_string())),
            }
        });
        m.add_method("plugins", |lua, this, ()| {
            let k = this.k()?;
            let t = lua.create_table()?;
            let overrides = k.plugin_overrides();
            for (i, (name, origin, active)) in k.plugin_status().into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("name", name.as_str())?;
                e.set("origin", origin)?;
                e.set("active", active)?;
                if let Some((_, o)) = overrides.iter().find(|(n, _)| *n == name) {
                    e.set("overrides", o.as_str())?;
                }
                t.set(i + 1, e)?;
            }
            Ok(t)
        });
        m.add_method("problems", |_, this, ()| Ok(this.k()?.problems()));
        // profile() -> { {at=ms, took=ms, label=}, ... } startup timeline + plugin load times
        // ctx:profile_mark(label): add a point to the /profile timeline (e.g. a cache invalidation)
        m.add_method("profile_mark", |_, _, label: String| {
            mare_shared::profile::mark(&label);
            Ok(())
        });
        m.add_method("profile", |lua, _, ()| {
            let t = lua.create_table()?;
            for (i, e) in mare_shared::profile::entries().into_iter().enumerate() {
                let r = lua.create_table()?;
                r.set("at", e.at.as_secs_f64() * 1000.0)?;
                r.set("took", e.took.as_secs_f64() * 1000.0)?;
                r.set("label", e.label)?;
                t.set(i + 1, r)?;
            }
            Ok(t)
        });
        m.add_meta_function(MetaMethod::Index, |lua, (ud, key): (AnyUserData, String)| {
            let this = ud.borrow::<Self>()?;
            let k = this.k()?;
            let id = this.id;
            drop(this);
            match key.as_str() {
                "name" => k.ctx_plugin(id).into_lua(lua),
                "id" => Ok(Value::Integer(id as i64)),
                "config" => Ok(k.ctx_config(id).map(Value::Table).unwrap_or(Value::Nil)),
                _ => k.service_proxy(&key, Value::UserData(ud)),
            }
        });
        m.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("ctx<{}>", this.k().ok().and_then(|k| k.ctx_plugin(this.id)).unwrap_or_default()))
        });
    }
}

/// Default answer time for a policy / rewrite listener that didn't set `timeout_ms` (SPEC §3.2:
/// a listener that never answers must still end in `deny`); `policy_timeout_ms` overrides it.
pub const DEFAULT_POLICY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn subscribe(
    lua: &Lua,
    k: &Kernel,
    ctx: u64,
    event: &str,
    func: Function,
    opts: Option<&Table>,
    once: bool,
) -> mlua::Result<Function> {
    let prio = opts.and_then(|o| o.get::<Option<i64>>("priority").ok().flatten()).unwrap_or(0);
    let timeout = match opts.map(|o| o.get::<Value>("timeout_ms")).transpose()? {
        None | Some(Value::Nil) => Some(
            k.config()
                .get("policy_timeout_ms")
                .and_then(|v| v.as_u64())
                .map(std::time::Duration::from_millis)
                .unwrap_or(DEFAULT_POLICY_TIMEOUT),
        ),
        Some(Value::Boolean(false)) => None,
        Some(Value::Integer(n)) if n <= 0 => None,
        Some(Value::Number(n)) if n <= 0.0 => None,
        Some(Value::Integer(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(Value::Number(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "timeout_ms must be a number of milliseconds or false, got {}",
                other.type_name()
            )));
        }
    };
    let id = k.on_with(ctx, event, func, prio, timeout)?;
    if let Some(slot) = opts.and_then(|o| o.get::<Option<String>>("slot").ok().flatten()) {
        k.set_listener_slot(id, &slot);
    }
    if once || opts.and_then(|o| o.get::<Option<bool>>("once").ok().flatten()).unwrap_or(false) {
        k.set_listener_once(id);
    }
    let w = k.weak();
    lua.create_function(move |_, ()| {
        if let Some(k) = Kernel::from_weak(&w) {
            k.off(id);
        }
        Ok(())
    })
}

fn timer(lua: &Lua, this: &Ctx, ms: f64, f: Function, repeat: bool) -> mlua::Result<AnyUserData> {
    let k = this.k()?;
    k.ctx_live(this.id)?;
    let plugin = k.ctx_plugin(this.id).unwrap_or_default();
    let every = std::time::Duration::from_millis(ms.max(if repeat { 1.0 } else { 0.0 }) as u64);
    let w = k.weak();
    let h = tokio::task::spawn_local(async move {
        let what = if repeat { "timer (every)" } else { "timer (after)" };
        loop {
            tokio::time::sleep(every).await;
            match f.call_async::<Value>(()).await {
                Ok(Value::Boolean(false)) if repeat => break,
                Ok(_) => {}
                Err(e) => {
                    if let Some(k) = Kernel::from_weak(&w) {
                        k.notify_error(&plugin, what, &e.to_string());
                    }
                    if !repeat {
                        break;
                    }
                }
            }
            if !repeat {
                break;
            }
        }
    });
    k.add_task(this.id, h.abort_handle())?;
    mare_shared::lua::TaskHandle::wrap(lua, h)
}

/// Install a root ctx (not owned by a plugin) — used by Rust frontends that need to call into Lua
/// with a ctx (e.g. tests).
pub fn root_ctx(k: &Kernel) -> mlua::Result<AnyUserData> {
    let id = {
        let mut st = k.st();
        let id = st.next_id;
        st.next_id += 1;
        st.ctxs.insert(
            id,
            CtxState {
                plugin: "<root>".into(),
                rank: (u8::MAX, usize::MAX),
                disposers: vec![],
                tasks: vec![],
                disposed: false,
                config: None,
            },
        );
        id
    };
    k.lua().create_userdata(Ctx { id, kernel: k.weak() })
}

pub fn lua_serde_check(lua: &Lua) -> mlua::Result<()> {
    let _ = lua.to_value(&serde_json::json!({}))?;
    Ok(())
}

/// One validated policy vote (SPEC §3.2).
struct Vote {
    decision: &'static str,
    reason: Option<String>,
    grant: &'static str,
    abort: bool,
    unavailable: bool,
    amendment: Option<Value>,
    sandbox: Option<Value>,
}

impl Vote {
    fn of(decision: &'static str) -> Self {
        Self {
            decision,
            reason: None,
            grant: "allow",
            abort: false,
            unavailable: false,
            amendment: None,
            sandbox: None,
        }
    }
    fn deny(reason: String) -> Self {
        Self { reason: Some(reason), ..Self::of("deny") }
    }
}

/// Strict vote validation (Cursor CLI hook output): `nil` (no objection), one of the strings
/// `"allow" | "deny" | "ask"`, or a table whose fields are all known and well-typed. Anything
/// else — an unknown decision, an unknown field, a wrong type — is invalid (`Err(why)`), which
/// the dispatcher counts as `deny`.
fn parse_vote(v: &Value) -> Result<Vote, String> {
    let decision = |s: &str| match s {
        "allow" => Ok("allow"),
        "deny" => Ok("deny"),
        "ask" => Ok("ask"),
        other => Err(format!("unknown decision `{other}` (allow, deny or ask)")),
    };
    match v {
        Value::Nil => Ok(Vote::of("allow")),
        Value::String(s) => decision(&s.to_string_lossy()).map(Vote::of),
        Value::Table(t) => {
            let mut vote = None::<Vote>;
            let mut fields: Vec<(String, Value)> = vec![];
            for pair in t.clone().pairs::<Value, Value>() {
                let (k, val) = pair.map_err(|e| e.to_string())?;
                let Value::String(k) = k else { return Err("non-string field".into()) };
                fields.push((k.to_string_lossy(), val));
            }
            if let Some((_, d)) = fields.iter().find(|(k, _)| k == "decision") {
                let Value::String(d) = d else { return Err("`decision` must be a string".into()) };
                vote = Some(Vote::of(decision(&d.to_string_lossy())?));
            }
            let mut vote = vote.ok_or("missing `decision`")?;
            for (k, val) in fields {
                match (k.as_str(), val) {
                    ("decision", _) => {}
                    ("reason", Value::String(s)) => vote.reason = Some(s.to_string_lossy()),
                    ("reason", Value::Nil) => {}
                    ("grant", Value::String(g)) if vote.decision == "allow" => {
                        vote.grant = match &*g.to_string_lossy() {
                            "allow" => "allow",
                            "allow_session" => "allow_session",
                            "allow_amend" => "allow_amend",
                            other => return Err(format!("unknown grant `{other}`")),
                        }
                    }
                    ("abort", Value::Boolean(b)) if vote.decision == "deny" => vote.abort = b,
                    ("unavailable", Value::Boolean(b)) if vote.decision == "deny" => vote.unavailable = b,
                    ("amendment", a @ Value::Table(_)) => vote.amendment = Some(a),
                    ("sandbox", sb @ (Value::Table(_) | Value::String(_))) => vote.sandbox = Some(sb),
                    ("arguments", _) => {
                        return Err(
                            "votes can't rewrite arguments (they are frozen before voting; rewrite in `tool/rewrite`)"
                                .into(),
                        );
                    }
                    (k, val) => return Err(format!("field `{k}` ({}) not allowed here", val.type_name())),
                }
            }
            Ok(vote)
        }
        other => Err(format!("a {} is not a vote", other.type_name())),
    }
}

/// Watchdog for the main VM: a runaway plugin callback (e.g. an infinite loop) would freeze
/// the single-threaded runtime. The runtime stamps `progress` from a tick task (which can only
/// run while Lua is yielded); the instruction hook aborts the running Lua code when the stamp
/// has stayed stale for `limit` while Lua kept executing.
///
/// The abort can't be swallowed: once it fires, the coroutine that ran away is latched — every
/// call and every instruction it executes raises again, so a `pcall` (or a loop of them) only
/// delays the error to its next instruction outside the protected call, up to the callback's
/// caller. The latch clears when the runtime makes progress again (Lua yielded). Implemented as
/// a raw Lua hook (mlua's hook can't change its own mask from inside), installed on the main
/// state and inherited by every coroutine.
pub fn install_watchdog(
    lua: &Lua,
    limit: std::time::Duration,
) -> mlua::Result<std::sync::Arc<std::sync::atomic::AtomicU64>> {
    use std::sync::atomic::Ordering;
    let w = std::sync::Arc::new(Watchdog {
        start: std::time::Instant::now(),
        progress: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        limit_ms: limit.as_millis() as u64,
        stall_since: std::sync::atomic::AtomicU64::new(0),
        latched: std::sync::atomic::AtomicUsize::new(0),
    });
    let ptr = std::sync::Arc::as_ptr(&w) as *mut std::ffi::c_void;
    // the VM owns the watchdog: the raw pointer stays valid as long as the hook can run
    lua.set_app_data(WatchdogHold(w.clone()));
    unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_pushlightuserdata(state, ptr);
            mlua::ffi::lua_rawsetp(state, mlua::ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
            mlua::ffi::lua_sethook(state, Some(watchdog_hook), mlua::ffi::LUA_MASKCOUNT, WATCHDOG_EVERY);
        })?;
    }
    // the tick task stores `start.elapsed()` here (it only runs while Lua is yielded)
    let stamp = w.progress.clone();
    let start = w.start;
    tokio::task::spawn_local(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            iv.tick().await;
            stamp.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    });
    Ok(w.progress.clone())
}

const WATCHDOG_EVERY: std::ffi::c_int = 1_000_000;
static WATCHDOG_KEY: u8 = 0;

struct Watchdog {
    start: std::time::Instant,
    progress: std::sync::Arc<std::sync::atomic::AtomicU64>,
    limit_ms: u64,
    /// ms (since start) when Lua was first seen running without progress; 0 = not stalled
    stall_since: std::sync::atomic::AtomicU64,
    /// the coroutine (lua_State address) that was aborted, until the runtime makes progress
    latched: std::sync::atomic::AtomicUsize,
}

struct WatchdogHold(#[allow(dead_code)] std::sync::Arc<Watchdog>);

unsafe extern "C-unwind" fn watchdog_hook(state: *mut mlua::ffi::lua_State, _ar: *mut mlua::ffi::lua_Debug) {
    use mlua::ffi;
    use std::sync::atomic::Ordering;
    unsafe {
        ffi::lua_rawgetp(state, ffi::LUA_REGISTRYINDEX, &WATCHDOG_KEY as *const u8 as *const _);
        let p = ffi::lua_touserdata(state, -1) as *const Watchdog;
        ffi::lua_settop(state, -2);
        if p.is_null() {
            return;
        }
        let w = &*p;
        let now = (w.start.elapsed().as_millis() as u64).max(1);
        let last = w.progress.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 1000 {
            // the runtime got control recently: nothing ran away (or it's over)
            w.stall_since.store(0, Ordering::Relaxed);
            w.latched.store(0, Ordering::Relaxed);
            if ffi::lua_gethookmask(state) != ffi::LUA_MASKCOUNT {
                ffi::lua_sethook(state, Some(watchdog_hook), ffi::LUA_MASKCOUNT, WATCHDOG_EVERY);
            }
            return;
        }
        let me = state as usize;
        let tripped = if w.latched.load(Ordering::Relaxed) == me {
            true
        } else {
            let since = match w.stall_since.load(Ordering::Relaxed) {
                0 => {
                    w.stall_since.store(now, Ordering::Relaxed);
                    now
                }
                t => t,
            };
            if now - since > w.limit_ms {
                // the next stalled callback gets a full limit of its own
                w.stall_since.store(0, Ordering::Relaxed);
                w.latched.store(me, Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if !tripped {
            return;
        }
        // latched: raise on every call and instruction of this coroutine from now on
        ffi::lua_sethook(state, Some(watchdog_hook), ffi::LUA_MASKCOUNT | ffi::LUA_MASKCALL, 1);
        let msg = format!("watchdog: Lua code ran for more than {}ms without yielding (aborted)\0", w.limit_ms);
        ffi::lua_pushstring(state, msg.as_ptr() as *const std::ffi::c_char);
        drop(msg);
        ffi::lua_error(state);
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    /// SPEC §6.7: the slow-callback budget counts the time a callback runs, not the time it waits.
    #[tokio::test]
    async fn timed_counts_polls_not_awaits() {
        let (_, waited) = timed(tokio::time::sleep(std::time::Duration::from_millis(30))).await;
        assert!(waited < SLOW_CALLBACK, "an await is not busy time: {waited:?}");
        let (_, spun) = timed(async {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_millis(5) {}
        })
        .await;
        assert!(spun >= std::time::Duration::from_millis(5), "{spun:?}");
    }
}
