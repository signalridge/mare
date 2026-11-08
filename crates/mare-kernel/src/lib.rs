//! Plugin kernel (Cordis-style).
//!
//! * every plugin gets its own `ctx`; everything registered through it is reclaimed on dispose
//! * services: `ctx:provide(name, impl)` / `inject = {...}`; later providers shadow earlier ones
//! * events: `emit` (notify all), `bail` (first non-nil wins), `waterfall` (sequential rewrite)
//! * static dependency resolution at startup (topological sort, cycles are an error)
//! * `/reload [plugin]` disposes and re-applies (plus dependents)

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use mlua::{
    AnyUserData, Function, IntoLua, Lua, LuaSerdeExt, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

use mare_shared::lua::{json_to_lua, lua_to_json};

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
    pub code: Option<&'static str>,
}

impl PluginSource {
    pub fn read(&self) -> anyhow::Result<String> {
        if let Some(p) = &self.path {
            let p = if p.is_dir() { p.join("init.lua") } else { p.clone() };
            return Ok(std::fs::read_to_string(&p)?);
        }
        Ok(self.code.unwrap_or("").to_string())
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
    pub inject: Vec<String>,
    pub optional: Vec<String>,
    pub provide: Vec<String>,
}

struct Listener {
    id: u64,
    ctx: u64,
    priority: i64,
    func: Function,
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
    taps: Vec<UnboundedSender<TapEvent>>,
    /// failures / skips for diagnostics
    problems: Vec<String>,
}

pub struct KernelInner {
    lua: Lua,
    state: Mutex<State>,
    config: Mutex<serde_json::Value>,
    make_proxy: Function,
}

#[derive(Clone)]
pub struct Kernel(pub Arc<KernelInner>);

const PRELUDE: &str = r#"
-- service proxies are cached per (impl, caller ctx); bound methods are memoized per proxy
local cache = setmetatable({}, { __mode = "k" })
local function make_proxy(impl, caller)
  if type(impl) ~= "table" then return impl end
  local by_impl = cache[impl]
  if not by_impl then
    by_impl = setmetatable({}, { __mode = "k" })
    cache[impl] = by_impl
  end
  local p = by_impl[caller]
  if p then return p end
  local bound = {}
  p = setmetatable({}, {
    __index = function(_, k)
      local v = impl[k]
      if type(v) == "function" then
        local b = bound[k]
        if not b or b.fn ~= v then
          b = { fn = v, w = function(_, ...) return v(impl, caller, ...) end }
          bound[k] = b
        end
        return b.w
      end
      return v
    end,
    __newindex = function(_, k, v) impl[k] = v end,
    __tostring = function() return "service proxy" end,
  })
  by_impl[caller] = p
  return p
end
return make_proxy
"#;

impl Kernel {
    pub fn new(lua: Lua, config: serde_json::Value) -> mlua::Result<Self> {
        let make_proxy: Function = lua.load(PRELUDE).set_name("@kernel/prelude").eval()?;
        // !Send by design (actor model: one thread owns the VM); Arc for Weak back-references.
        #[allow(clippy::arc_with_non_send_sync)]
        Ok(Self(Arc::new(KernelInner {
            lua,
            state: Mutex::new(State { next_id: 1, ..Default::default() }),
            config: Mutex::new(config),
            make_proxy,
        })))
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

    pub fn add_tap(&self, tx: UnboundedSender<TapEvent>) {
        self.st().taps.push(tx);
    }

    pub fn problems(&self) -> Vec<String> {
        self.st().problems.clone()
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
        let code = src.read()?;
        let lua = self.lua();
        // every plugin runs in its own environment table (globals isolated, reads fall back to _G)
        let env = mare_shared::lua::isolated_env(lua)?;
        let table: Table = lua
            .load(&code)
            .set_name(src.chunk_name())
            .set_environment(env)
            .eval()
            .map_err(|e| anyhow::anyhow!("loading plugin {}: {e}", src.name_hint))?;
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
        Ok(PluginDef { name, source: src.clone(), table, inject, optional, provide })
    }

    /// Register definitions; a later definition with the same name replaces an earlier one.
    pub fn set_defs(&self, defs: Vec<PluginDef>) {
        let mut out: Vec<PluginDef> = Vec::new();
        for d in defs {
            if let Some(pos) = out.iter().position(|x| x.name == d.name) {
                out.remove(pos);
            }
            out.push(d);
        }
        self.st().defs = out;
    }

    pub fn def_names(&self) -> Vec<String> {
        self.st().defs.iter().map(|d| d.name.clone()).collect()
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
            Value::Table(_) => lua_to_json(lua, defaults.clone())?,
            _ => serde_json::Value::Object(Default::default()),
        };
        if let Some(u) = user {
            merge_json(&mut merged, u);
        }
        match json_to_lua(lua, &merged)? {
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
        let ctx = self.lua().create_userdata(Ctx { id, kernel: self.weak() })?;
        let apply: Option<Function> = d.table.get("apply")?;
        if let Some(apply) = apply
            && let Err(e) = apply.call_async::<()>((ctx, cfg)).await
        {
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
                tracing::warn!("dispose hook of {plugin} failed: {e}");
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
    pub async fn reload(&self, name: Option<&str>) -> anyhow::Result<Vec<String>> {
        let targets: Vec<String> = match name {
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
        // dispose in reverse activation order
        let order = self.st().order.clone();
        for n in order.iter().rev() {
            if targets.contains(n) {
                self.dispose_plugin(n).await;
            }
        }
        // re-evaluate sources
        let defs = self.st().defs.clone();
        let mut new_defs = Vec::with_capacity(defs.len());
        for d in defs {
            if targets.contains(&d.name) {
                match self.load_def(&d.source) {
                    Ok(nd) => new_defs.push(nd),
                    Err(e) => {
                        self.st().problems.push(format!("{e}"));
                        new_defs.push(d);
                    }
                }
            } else {
                new_defs.push(d);
            }
        }
        self.st().defs = new_defs.clone();
        let (order, failed) = Self::resolve_partial(&new_defs);
        for (i, e) in failed {
            self.st().problems.push(format!("plugin {} not started: {e}", new_defs[i].name));
        }
        let mut applied = vec![];
        for i in order {
            let d = &new_defs[i];
            if targets.contains(&d.name) {
                match self.apply(d).await {
                    Ok(()) => applied.push(d.name.clone()),
                    Err(e) => self.st().problems.push(format!("plugin {} failed: {e}", d.name)),
                }
            }
        }
        self.emit("kernel/reloaded", MultiValue::new()).await;
        Ok(applied)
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

    /// Service proxy bound to a caller ctx (methods receive `(impl, caller, ...)`).
    pub fn service_proxy(&self, name: &str, caller: Value) -> mlua::Result<Value> {
        match self.service(name) {
            Some(v) => self.0.make_proxy.call((v, caller)),
            None => Ok(Value::Nil),
        }
    }

    // ------------------------------------------------------------------
    // events
    // ------------------------------------------------------------------

    pub fn on(&self, ctx: u64, event: &str, func: Function, priority: i64) -> mlua::Result<u64> {
        self.ctx_live(ctx)?;
        let mut st = self.st();
        let id = st.next_id;
        st.next_id += 1;
        let v = st.listeners.entry(event.to_string()).or_default();
        v.push(Listener { id, ctx, priority, func });
        // higher priority first; stable for equal priorities (registration order)
        v.sort_by_key(|l| std::cmp::Reverse(l.priority));
        Ok(id)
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

    fn alive(&self, event: &str, id: u64) -> bool {
        self.st().listeners.get(event).is_some_and(|v| v.iter().any(|l| l.id == id))
    }

    pub fn listener_count(&self, event: &str) -> usize {
        self.st().listeners.get(event).map(|v| v.len()).unwrap_or(0)
    }

    fn tap(&self, event: &str, args: &MultiValue) {
        let taps = {
            let st = self.st();
            if st.taps.is_empty() {
                return;
            }
            st.taps.clone()
        };
        let payload = match args.iter().next() {
            Some(v) => lua_to_json(self.lua(), v.clone()).unwrap_or(serde_json::Value::Null),
            None => serde_json::Value::Null,
        };
        let mut dead = false;
        for t in &taps {
            if t.send(TapEvent { name: event.to_string(), payload: payload.clone() }).is_err() {
                dead = true;
            }
        }
        if dead {
            self.st().taps.retain(|t| !t.is_closed());
        }
    }

    fn report(&self, event: &str, plugin: &str, e: &mlua::Error) {
        let msg = format!("[{plugin}] listener for `{event}` failed: {e}");
        tracing::warn!("{msg}");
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

    /// Notify every listener in order; return values are ignored.
    pub async fn emit(&self, event: &str, args: MultiValue) {
        record_event(event);
        self.tap(event, &args);
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            if let Err(e) = f.call_async::<()>(args.clone()).await {
                self.report(event, &plugin, &e);
            }
        }
    }

    /// First listener returning a non-nil value wins.
    pub async fn bail(&self, event: &str, args: MultiValue) -> Value {
        record_event(event);
        self.tap(event, &args);
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            match f.call_async::<Value>(args.clone()).await {
                Ok(Value::Nil) => {}
                Ok(v) => return v,
                Err(e) => self.report(event, &plugin, &e),
            }
        }
        Value::Nil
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
            let mut args = MultiValue::new();
            args.push_back(value.clone());
            args.extend(extra.iter().cloned());
            match f.call_async::<Value>(args).await {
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
        m.add_method("on", |lua, this, (event, func, opts): (String, Function, Option<Table>)| {
            let k = this.k()?;
            let prio = opts.and_then(|o| o.get::<Option<i64>>("priority").ok().flatten()).unwrap_or(0);
            let id = k.on(this.id, &event, func, prio)?;
            let w = k.weak();
            lua.create_function(move |_, ()| {
                if let Some(k) = Kernel::from_weak(&w) {
                    k.off(id);
                }
                Ok(())
            })
        });
        m.add_async_method("emit", |lua, this, (event, rest): (String, MultiValue)| async move {
            let k = this.k()?;
            k.emit(&event, args_from(&lua, rest)).await;
            Ok(())
        });
        m.add_async_method("bail", |lua, this, (event, rest): (String, MultiValue)| async move {
            let k = this.k()?;
            Ok(k.bail(&event, args_from(&lua, rest)).await)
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
            let h = tokio::task::spawn_local(async move {
                if let Err(e) = f.call_async::<()>(args).await {
                    tracing::warn!("task of {plugin} failed: {e}");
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
            for (i, (name, origin, active)) in k.plugin_status().into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("name", name)?;
                e.set("origin", origin)?;
                e.set("active", active)?;
                t.set(i + 1, e)?;
            }
            Ok(t)
        });
        m.add_method("problems", |_, this, ()| Ok(this.k()?.problems()));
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

/// Watchdog for the main VM: a runaway plugin callback (e.g. an infinite loop) would freeze
/// the single-threaded runtime. The runtime stamps `progress` from a tick task (which can only
/// run while Lua is yielded); the instruction hook aborts the running Lua code when the stamp
/// has stayed stale for `limit` while Lua kept executing.
pub fn install_watchdog(
    lua: &Lua,
    limit: std::time::Duration,
) -> mlua::Result<std::sync::Arc<std::sync::atomic::AtomicU64>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let start = std::time::Instant::now();
    let progress = std::sync::Arc::new(AtomicU64::new(0));
    let p2 = progress.clone();
    let stall_since = std::sync::Mutex::new(None::<u64>);
    lua.set_global_hook(mlua::HookTriggers::new().every_nth_instruction(1_000_000), move |_, _| {
        let now = start.elapsed().as_millis() as u64;
        let last = p2.load(Ordering::Relaxed);
        let mut stall = stall_since.lock().unwrap();
        if now.saturating_sub(last) < 1000 {
            *stall = None;
            return Ok(mlua::VmState::Continue);
        }
        let since = *stall.get_or_insert(now);
        if now - since > limit.as_millis() as u64 {
            *stall = None;
            return Err(mlua::Error::runtime(format!(
                "watchdog: Lua code ran for more than {}s without yielding (aborted)",
                limit.as_secs()
            )));
        }
        Ok(mlua::VmState::Continue)
    })?;
    // the tick task (spawned by the host) stores `start.elapsed()` here
    let stamp = progress.clone();
    tokio::task::spawn_local(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            iv.tick().await;
            stamp.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    });
    Ok(progress)
}
