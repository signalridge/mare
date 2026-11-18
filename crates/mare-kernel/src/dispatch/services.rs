//! The service registry: provide / inject and the proxy prelude that resolves on every access.

use std::collections::BTreeSet;

use mlua::{Table, Value};

use crate::{Kernel, Origin, ServiceContract, ServiceEntry};

/// A value admitted under its contract, not registered yet ([`Kernel::admit_service`]).
pub(crate) struct Admitted {
    rank: (u8, usize),
    contract: ServiceContract,
    exports: Option<super::service_rpc::ServiceExports>,
    unconfined: bool,
    implemented: BTreeSet<String>,
}

impl Admitted {
    /// A full contract: its value is reached through the guards. A name-only contract has none.
    pub(crate) fn full(&self) -> bool {
        self.contract.full
    }

    /// The methods the contract declares for Lua callers (lua, spi, both; not remote-only). A
    /// name-only contract's methods are all Lua methods: mare.Service wraps them with the session
    /// barrier only (no typed guard, no owner switch).
    pub(crate) fn lua_methods(&self) -> Vec<String> {
        if !self.contract.full {
            return self.contract.required.iter().chain(&self.contract.optional).cloned().collect();
        }
        self.contract
            .methods
            .iter()
            .filter(|(_, spec)| spec.expose != super::contracts::Expose::Remote)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The methods a full contract exposes to remote callers only: not Lua API (a Lua caller is
    /// refused; the JSON export path calls them, [`super::service_rpc::take_export`]).
    pub(crate) fn remote_methods(&self) -> Vec<String> {
        if !self.contract.full {
            return vec![];
        }
        self.contract
            .methods
            .iter()
            .filter(|(_, spec)| spec.expose == super::contracts::Expose::Remote)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The per-method guard the proxy prelude uses (`service_rpc.rs` `guard()`): `typed`,
    /// `registration`, `enter(...)`, `leave(packed)`, `fail(err)`. None for a name-only contract.
    pub(crate) fn method_guard(&self, method: &str) -> Option<Table> {
        self.exports.as_ref().and_then(|exports| exports.guards.get(method).cloned())
    }

    /// The contract's `registration = true` methods.
    pub(crate) fn registrations(&self) -> Vec<String> {
        self.contract.methods.iter().filter(|(_, spec)| spec.registration).map(|(name, _)| name.clone()).collect()
    }
}

pub(crate) const PRELUDE: &str = r#"
-- Service references resolve on every access and every call (SPEC §3.2): a proxy is bound to
-- (service name, caller ctx), not to one implementation, so when the provider is disposed or
-- shadowed, the next call goes to whoever provides the service now. Proxies are cached per
-- (caller, name); bound methods are memoized per method name.
local check = ... -- host-owned poisoned-session admission barrier
local resolve -- set by the kernel: name -> current implementation (or nil)
local guard -- set by the kernel: (name, method, pinned?) -> nil | false | guard
local restricted -- set by the kernel: () -> whether this work runs for a peer
local cache = setmetatable({}, { __mode = "k" })
local NOCALLER = {}
-- Errors raised here are values {code, message}, like the kernel's guard errors.
local ERROR = { __name = "mare.Error", __tostring = function(e) return e.code .. ": " .. e.message end }
local function deny(name, k, level)
  error(setmetatable({ code = "denied", message = ("%s.%s is not in its contract")
    :format(name, tostring(k)) }, ERROR), level)
end
-- Authorize a call before anything reads the implementation (a provider's __index runs no code
-- for a refused call). The guard of the provider being called (`pinned` for a view that holds
-- one): nil = no full contract; false = a full contract without this method, refused for every
-- caller (SPEC 5.8.1: the contract is the whole public surface);
-- a guard checks the caller's grant and the arguments. A withdrawn pinned provider is refused.
local function admit(name, k, pinned, ...)
  local g = guard(name, k, pinned)
  if g == false then deny(name, k, 4) end
  if g == "absent" then
    error(setmetatable({ code = "method_not_found",
      message = ("%s.%s is not implemented by this provider"):format(name, k) }, ERROR), 4)
  end
  if g == nil then
    if pinned ~= nil then
      error(setmetatable({ code = "unavailable",
        message = ("service `%s` was withdrawn; this view is no longer valid"):format(name) }, ERROR), 4)
    end
    return nil
  end
  local err = g.enter(...)
  if err ~= nil then error(err, 4) end
  return g
end
-- Run an admitted call and settle its result under the guard.
local function finish(g, fn, cur, caller, ...)
  if g == nil then return fn(cur, caller, ...) end
  -- the provider's own errors become error values too: core and declared codes keep their
  -- data, anything else is a bounded `internal` (SPEC 5.8.1)
  local r = table.pack(pcall(fn, cur, caller, ...))
  if not r[1] then error(g.fail(r[2]), 3) end
  if not g.typed then return table.unpack(r, 2, r.n) end
  local value, failure = g.leave(table.pack(table.unpack(r, 2, r.n)))
  if failure ~= nil then error(failure, 3) end
  return value
end
-- Under a full contract a key it does not declare is refused before the provider is read, for
-- every caller. A declared method is handed out bound, without reading the provider, for every
-- caller; an optional method the registration did not implement reads as nil.
local function contract_key(name, k, pinned)
  local g = guard(name, k, pinned)
  if g == false then deny(name, k, 3) end
  if g == "absent" then return "absent" end
  -- a declared method present at registration is handed out bound for every caller: whether it
  -- exists goes by the registration snapshot (as for JSON callers), never by re-reading the table
  return g ~= nil
end
-- `ctx:service(name)` outside the provider's own unrestricted code: the selected provider,
-- pinned (identity is stable per provider), called like the implementation itself
-- (`view:method(caller, ...)`), every method under its contract guard.
-- keyed by provider, then by service name: one table may be provided under several names, and
-- each name's view checks that name's contract
-- A view pins one registration (`seq`, unique per provide): withdrawn, it stays refused, and the
-- same table provided again is a new registration with a new view.
local pinned_views = setmetatable({}, { __mode = "k" })
local function pinned_view(name, impl, seq)
  local by_name = pinned_views[impl]
  if not by_name then
    -- weak values: a view nobody holds is collected (one per registration would otherwise
    -- pile up while the table is provided again and again); one still held keeps its seq and
    -- so stays refused once its registration is withdrawn
    by_name = setmetatable({}, { __mode = "v" })
    pinned_views[impl] = by_name
  end
  local key = name .. "\0" .. tostring(seq)
  local p = by_name[key]
  if p then return p end
  local bound = {}
  local function bind(k)
    local b = bound[k]
    if not b then
      b = function(_, caller, ...)
        check(name, k)
        local g = admit(name, k, seq, ...)
        local fn = impl[k]
        if type(fn) ~= "function" then
          error(("service `%s` has no method `%s`"):format(name, tostring(k)), 2)
        end
        return finish(g, fn, impl, caller, ...)
      end
      bound[k] = b
    end
    return b
  end
  p = setmetatable({}, {
    __index = function(_, k)
      if type(k) == "string" then check(name, k) end
      local declared = contract_key(name, k, seq)
      if declared == "absent" then return nil end
      if declared then return bind(k) end
      local v = impl[k]
      if type(v) ~= "function" then return v end
      return bind(k)
    end,
    __newindex = function() error(("service view `%s` is read-only"):format(name), 2) end,
    __tostring = function() return "service view: " .. name end,
  })
  by_name[key] = p
  return p
end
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
  -- resolved again at call time: a method reference kept across a provider change still reaches
  -- the live implementation, under that provider's contract guard, authorized before it is read
  -- (SPEC 5.8.1: one semantics for Lua and JSON callers)
  local function bind(k)
    local b = bound[k]
    if not b then
      b = function(_, ...)
        check(name, k)
        local g = admit(name, k, nil, ...)
        local cur = current(name)
        local fn = cur[k]
        if type(fn) ~= "function" then
          error(("service `%s` has no method `%s`"):format(name, tostring(k)), 2)
        end
        return finish(g, fn, cur, caller, ...)
      end
      bound[k] = b
    end
    return b
  end
  p = setmetatable({}, {
    __index = function(_, k)
      -- A provider's __index may run arbitrary Lua. Check before resolving it, not only
      -- when the bound function is called.
      if type(k) == "string" then check(name, k) end
      local declared = contract_key(name, k, nil)
      if declared == "absent" then return nil end
      if declared then return bind(k) end
      local v = current(name)[k]
      if type(v) ~= "function" then return v end
      return bind(k)
    end,
    __newindex = function(_, k, v) current(name)[k] = v end,
    __tostring = function() return "service proxy: " .. name end,
  })
  by_caller[name] = p
  return p
end
return make_proxy, function(f, g, r) resolve, guard, restricted = f, g, r end, pinned_view
"#;

pub(crate) use super::contracts::parse_contracts;

impl Kernel {
    /// Register a service. The stack is ordered by origin priority (builtin < package < user <
    /// project, then load order) — not by apply order — so a user override always wins, even
    /// when the builtin it shadows is applied later or reloaded.
    fn contract_problem(&self, plugin: &str, name: &str, error: Option<&str>) {
        let prefix = format!("plugin {plugin} service contract `{name}`: ");
        let mut st = self.st();
        st.problems.retain(|p| !p.starts_with(&prefix));
        if let Some(error) = error {
            st.problems.push(format!("{prefix}{error}"));
        }
    }

    /// Install built-in contracts before plugins start; they cannot be replaced by providers.
    pub fn install_service_contracts(&self, contracts: Table) -> mlua::Result<()> {
        let contracts = parse_contracts(self.lua(), Value::Table(contracts))?;
        let mut st = self.st();
        if !st.services.is_empty() || !st.contracts.is_empty() {
            return Err(mlua::Error::runtime("service contracts must be installed before services"));
        }
        st.contracts = contracts;
        Ok(())
    }

    /// The contract a new provider of `name` must implement: built in, declared by a plugin, or
    /// the one the current runtime provider registered. None when the name is new.
    pub fn declared_contract(&self, name: &str) -> Option<ServiceContract> {
        self.static_contract(name).or_else(|| {
            self.st()
                .services
                .get(name)
                .and_then(|entries| entries.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
                .map(|entry| entry.contract.clone())
        })
    }

    /// The contract declared for `name` (installed or in a plugin definition), not the runtime
    /// one a live provider brought: what a replacement of that provider is held to.
    pub fn static_contract(&self, name: &str) -> Option<ServiceContract> {
        let st = self.st();
        st.contracts.get(name).or_else(|| st.defs.iter().find_map(|d| d.contracts.get(name))).cloned()
    }

    pub fn provide(&self, ctx: u64, name: &str, value: Value) -> mlua::Result<()> {
        self.provide_options(ctx, name, value, None).map(|_| ())
    }

    pub(crate) fn provide_options(
        &self,
        ctx: u64,
        name: &str,
        value: Value,
        options: Option<Table>,
    ) -> mlua::Result<u64> {
        let admitted = self.admit_service(ctx, name, &value, options, false)?;
        self.register_admitted(ctx, name, value, admitted)
    }

    /// A dry run of a provide's admission (the same checks, nothing registered): a caller that
    /// replaces its own registration of `name` runs it before withdrawing the old one, so a
    /// replacement the admission refuses (a declared contract's required method missing, a bad
    /// schema or `expose`) leaves the old provider serving. `replacing`: the caller's own current
    /// registration goes first, so its runtime contract does not bind the new one.
    /// (ck2-quick review item 3; coordinator-approved addition to this frozen file.)
    pub fn check_admission(
        &self,
        ctx: u64,
        name: &str,
        value: &Value,
        options: Option<Table>,
        replacing: bool,
    ) -> mlua::Result<()> {
        self.admit_service(ctx, name, value, options, replacing).map(|_| ())
    }

    /// The admission half of a provide (CK-2 `prims.contracts.admit`): the contract is selected
    /// (declared, or the runtime one, never replaced by a different one) and the value is checked
    /// against it. Nothing is registered. `replacing`: the current provider is the caller's own,
    /// withdrawn before this one registers (its runtime contract does not bind this one).
    pub(crate) fn admit_service(
        &self,
        ctx: u64,
        name: &str,
        value: &Value,
        options: Option<Table>,
        replacing: bool,
    ) -> mlua::Result<Admitted> {
        let options = super::service_rpc::parse_options(self.lua(), name, options)?;
        let (rank, plugin, contract) = {
            let mut st = self.st();
            let (rank, plugin) = match st.ctxs.get(&ctx) {
                Some(c) if !c.disposed => (c.rank, c.plugin.clone()),
                _ => return Err(mlua::Error::runtime("ctx is disposed")),
            };
            if plugin != "<root>" {
                let names = st.provided.entry(plugin.clone()).or_default();
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
            }
            if options.contract.is_none()
                && plugin != "<root>"
                && let Some(d) = st.defs.iter().find(|d| d.name == plugin)
                && !d.provide.iter().any(|p| p == name)
            {
                return Err(mlua::Error::runtime(format!(
                    "plugin `{plugin}` provides `{name}` but does not declare it in `provide`"
                )));
            }
            let declarations: Vec<&ServiceContract> = st
                .contracts
                .get(name)
                .into_iter()
                .chain(st.defs.iter().filter_map(|d| d.contracts.get(name)))
                .collect();
            let previous = st
                .services
                .get(name)
                .filter(|_| !replacing)
                .and_then(|entries| entries.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
                .map(|entry| entry.contract.clone());
            let same = |one: &ServiceContract, two: &ServiceContract| {
                one.required.iter().collect::<BTreeSet<_>>() == two.required.iter().collect::<BTreeSet<_>>()
                    && one.optional.iter().collect::<BTreeSet<_>>() == two.optional.iter().collect::<BTreeSet<_>>()
                    && one.methods == two.methods
                    && one.errors == two.errors
                    // an empty full contract is not the empty name-only form (its proxy guards)
                    && one.full == two.full
            };
            let contract = match (declarations.as_slice(), options.contract.as_ref()) {
                ([one], Some(proposed)) if !same(one, proposed) => {
                    Err(format!("service `{name}` contract cannot be replaced"))
                }
                ([one], _) => Ok((*one).clone()),
                ([], Some(proposed)) if previous.as_ref().is_some_and(|previous| !same(previous, proposed)) => {
                    Err(format!("service `{name}` runtime contract cannot be replaced"))
                }
                ([], Some(proposed)) => Ok(proposed.clone()),
                ([], None) => previous.ok_or_else(|| format!("service `{name}` has no declared contract")),
                _ => Err(format!("service `{name}` has multiple declared contracts")),
            };
            (rank, plugin, contract)
        };
        let contract = match contract {
            Ok(contract) => contract,
            Err(message) => {
                self.contract_problem(&plugin, name, Some(&message));
                return Err(mlua::Error::runtime(message));
            }
        };
        let exports = super::service_rpc::ServiceExports::derive(self.lua(), name, &contract)?;
        // Table::get performs Lua indexing, including __index. Do not hold the kernel lock:
        // an __index function may call back into the kernel.
        let validate = || -> mlua::Result<BTreeSet<String>> {
            let Value::Table(table) = value else {
                return Err(mlua::Error::runtime(format!("service `{name}` must be a table")));
            };
            for method in &contract.required {
                if !matches!(table.get::<Value>(method.as_str())?, Value::Function(_)) {
                    return Err(mlua::Error::runtime(format!(
                        "service `{name}` requires method `{method}` (function)"
                    )));
                }
            }
            let mut implemented: BTreeSet<String> = contract.required.iter().cloned().collect();
            for method in &contract.optional {
                match table.get::<Value>(method.as_str())? {
                    Value::Nil => {}
                    Value::Function(_) => {
                        implemented.insert(method.clone());
                    }
                    _ => {
                        return Err(mlua::Error::runtime(format!(
                            "service `{name}` optional method `{method}` must be a function"
                        )));
                    }
                }
            }
            // the provider's layers, most derived first: the table, then (a mare.Service) its class
            // and the class's `super` chain up to mare.Service, or (a plain table) the prototype
            // tables its `__index` chain names. A cordis class's `__index` is a function (its
            // accessors), so the class chain is followed through `super`; it stops at mare.Service by
            // identity (the table, rawequal), never by name. In a class layer the
            // framework's own keys (`__*`, `new`, `is`, `constructor`) are not methods
            // A chain that repeats a table, or one deeper than LAYERS, is refused: never admitted
            // with only the layers seen so far checked.
            const LAYERS: usize = 16;
            let base: Option<Table> = self.lua().named_registry_value(super::contract_prims::SERVICE_BASE).ok();
            let mut layers: Vec<(Table, bool)> = vec![(table.clone(), false)];
            let mut seen = std::collections::HashSet::from([table.to_pointer()]);
            let too_deep =
                || mlua::Error::runtime(format!("service `{name}`: its class chain is deeper than {LAYERS} layers"));
            // a cordis class is marked `__class` (cordis.class)
            let class =
                table.metatable().filter(|meta| matches!(meta.raw_get::<Value>("__class"), Ok(Value::Boolean(true))));
            let is_class = class.is_some();
            let mut current = match class {
                Some(class) => Some(class),
                None => table.metatable().and_then(|meta| meta.raw_get::<Option<Table>>("__index").ok().flatten()),
            };
            while let Some(layer) = current.take() {
                if base.as_ref().is_some_and(|base| base.to_pointer() == layer.to_pointer()) {
                    break;
                }
                if !seen.insert(layer.to_pointer()) {
                    return Err(mlua::Error::runtime(format!("service `{name}`: its class chain repeats a table")));
                }
                if layers.len() > LAYERS {
                    return Err(too_deep());
                }
                current = if is_class {
                    layer.raw_get::<Option<Table>>("super").ok().flatten()
                } else {
                    layer.metatable().and_then(|meta| meta.raw_get::<Option<Table>>("__index").ok().flatten())
                };
                layers.push((layer, is_class));
            }
            // ... and a `_`-prefixed method is the provider's own helper (the private-name convention
            // of SPEC 5.8.1), not public surface
            let framework = |key: &str| key.starts_with('_') || matches!(key, "new" | "is" | "constructor");
            // the depth of the most derived layer defining `key` as a function
            let depth = |key: &str| {
                layers.iter().position(|(layer, _)| matches!(layer.raw_get::<Value>(key), Ok(Value::Function(_))))
            };
            // a method that performs another's operation (`authorizes`: select_model performs
            // set_model, and restoration and tree navigation use it) is where a provider puts its
            // constraint: overriding the public one alone would leave those paths unconstrained.
            // The layer that defines the public method must define a performer too, or a more
            // derived one must: one inherited from a parent class does not see the override's
            // constraint.
            let mut performers: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
            for (method, spec) in &contract.methods {
                if let Some(public) = &spec.authorizes {
                    performers.entry(public.as_str()).or_default().push(method.as_str());
                }
            }
            for (public, methods) in performers {
                let Some(at) = depth(public) else { continue };
                if !methods.iter().any(|method| depth(method).is_some_and(|d| d <= at)) {
                    let list = methods.join("`, `");
                    return Err(mlua::Error::runtime(format!(
                        "service `{name}` overrides `{public}` without `{list}`: every `{public}` goes through them (restoration and tree navigation too), so a constraint belongs there"
                    )));
                }
            }
            // a full contract is the whole public surface: a function it does not declare is
            // either declared (lua/spi) or kept local to the provider (SPEC 5.8.1 part one)
            if contract.full {
                let mut undeclared = BTreeSet::new();
                for (layer, class) in &layers {
                    for pair in layer.clone().pairs::<Value, Value>() {
                        let (key, value) = pair?;
                        if let (Value::String(key), Value::Function(_)) = (&key, &value) {
                            let key = key.to_string_lossy();
                            if !(*class && framework(&key)) && !contract.methods.contains_key(&key) {
                                undeclared.insert(format!("`{key}`"));
                            }
                        }
                    }
                }
                if !undeclared.is_empty() {
                    let one = undeclared.len() == 1;
                    let list = undeclared.into_iter().collect::<Vec<_>>().join(", ");
                    let (noun, verb, them) = if one { ("method", "is", "it") } else { ("methods", "are", "them") };
                    return Err(mlua::Error::runtime(format!(
                        "service `{name}` {noun} {list} {verb} not in its contract (declare {them}, or keep {them} local to the provider)"
                    )));
                }
            }
            Ok(implemented)
        };
        let implemented = match validate() {
            Ok(implemented) => implemented,
            Err(e) => {
                self.contract_problem(&plugin, name, Some(&e.to_string()));
                return Err(e);
            }
        };
        self.contract_problem(&plugin, name, None);
        Ok(Admitted { rank, contract, exports, unconfined: options.unconfined, implemented })
    }

    /// The registry half: `name` is provided by `ctx` with what [`Kernel::admit_service`] admitted.
    pub(crate) fn register_admitted(
        &self,
        ctx: u64,
        name: &str,
        value: Value,
        admitted: Admitted,
    ) -> mlua::Result<u64> {
        let Admitted { rank, contract, exports, unconfined, implemented } = admitted;
        let mut st = self.st();
        if !st.ctxs.get(&ctx).is_some_and(|c| !c.disposed) {
            return Err(mlua::Error::runtime("ctx is disposed"));
        }
        let seq = st.next_id;
        st.next_id += 1;
        let v = st.services.entry(name.to_string()).or_default();
        let pos = v.iter().position(|e| e.rank > rank).unwrap_or(v.len());
        v.insert(
            pos,
            ServiceEntry {
                ctx,
                seq,
                rank,
                value,
                contract,
                lifetime: tokio_util::sync::CancellationToken::new(),
                exports,
                unconfined,
                implemented,
            },
        );
        drop(st);
        Ok(seq)
    }

    /// The services plugin `plugin` called `ctx:provide` for since its latest apply, including
    /// ones refused for not being declared in `provide`.
    pub fn provided(&self, plugin: &str) -> Vec<String> {
        self.st().provided.get(plugin).cloned().unwrap_or_default()
    }

    pub fn service(&self, name: &str) -> Option<Value> {
        let found = self
            .st()
            .services
            .get(name)
            .and_then(|v| v.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
            .map(|e| e.value.clone());
        found.or_else(|| self.cordis_service(name))
    }

    /// A service the cordis tree provides, once boot.lua ran.
    fn cordis_service(&self, name: &str) -> Option<Value> {
        let booted = self.lua().named_registry_value::<mlua::Table>("mare.cordis_boot").ok()?;
        let lookup: mlua::Function = booted.get("service").ok()?;
        match lookup.call::<Value>(name).ok()? {
            Value::Nil => None,
            v => Some(v),
        }
    }

    /// The currently selected service provider, for diagnostics. This identifies who supplied
    /// the service; it does not assert that the provider enforces a particular policy.
    pub fn service_provider(&self, name: &str) -> Option<(String, Origin)> {
        let st = self.st();
        let service = st.services.get(name)?.iter().rev().find(|entry| !entry.lifetime.is_cancelled())?;
        let ctx = st.ctxs.get(&service.ctx)?;
        let def = st.defs.iter().find(|def| def.name == ctx.plugin)?;
        Some((ctx.plugin.clone(), def.source.origin))
    }

    /// Service proxy bound to a caller ctx (methods receive `(impl, caller, ...)`).
    /// The proxy resolves the provider on every access and call, so it keeps working across
    /// provider changes and falls back to the next provider when the current one is disposed.
    pub fn service_proxy(&self, name: &str, caller: Value) -> mlua::Result<Value> {
        match self.service(name) {
            // a cordis Service (mare.Service, CK-3) is returned as it is: its methods take no
            // caller argument (`self.ctx` is the caller), so the proxy must not insert one
            // (coordinator-approved change to this frozen file)
            Some(value) if self.is_cordis_service(&value) => Ok(value),
            Some(_) => self.0.make_proxy.call((name, caller)),
            None => Ok(Value::Nil),
        }
    }

    /// Is `value` a cordis Service instance (mare.Service included)? `cordis.Service.is`, compiled
    /// once per VM; false while the cordis library is not loaded.
    pub fn is_cordis_service(&self, value: &Value) -> bool {
        const KEY: &str = "mare.is_cordis_service";
        let Value::Table(_) = value else { return false };
        let lua = self.lua();
        let is = match lua.named_registry_value::<mlua::Function>(KEY) {
            Ok(f) => f,
            Err(_) => {
                let Ok(f) = lua
                    .load("local ok, cordis = pcall(require, 'cordis') return function(v) return ok and cordis.Service.is(v) or false end")
                    .set_name("=cordis service kind")
                    .call::<mlua::Function>(())
                else {
                    return false;
                };
                let _ = lua.set_named_registry_value(KEY, f.clone());
                f
            }
        };
        is.call::<bool>(value.clone()).unwrap_or(false)
    }
}
