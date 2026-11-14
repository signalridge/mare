//! The service registry: provide / inject and the proxy prelude that resolves on every access.

use std::collections::{BTreeMap, BTreeSet};

use mlua::{Table, Value};

use crate::{Kernel, Origin, ServiceContract, ServiceEntry};

pub(crate) const PRELUDE: &str = r#"
-- Service references resolve on every access and every call (SPEC §3.2): a proxy is bound to
-- (service name, caller ctx), not to one implementation, so when the provider is disposed or
-- shadowed, the next call goes to whoever provides the service now. Proxies are cached per
-- (caller, name); bound methods are memoized per method name.
local check = ... -- host-owned poisoned-session admission barrier
local resolve -- set by the kernel: name -> current implementation (or nil)
local cache = setmetatable({}, { __mode = "k" })
local NOCALLER = {}
-- `ctx:service("agent")` retains a particular provider and does not bind a caller.
-- Cache by provider, so identity checks still detect replacement, and guard cached methods.
local agent_views = setmetatable({}, { __mode = "k" })
local function agent_view(impl)
  local p = agent_views[impl]
  if p then return p end
  local bound = {}
  p = setmetatable({}, {
    __index = function(_, k)
      if type(k) == "string" then check("agent", k) end
      local v = impl[k]
      if type(v) ~= "function" then return v end
      local item = bound[k]
      if not item or item.fn ~= v then
        local f = v
        local wrapper = function(...)
          check("agent", k)
          local args = table.pack(...)
          if args[1] == p then args[1] = impl end
          return f(table.unpack(args, 1, args.n))
        end
        item = { fn = v, wrapper = wrapper }
        bound[k] = item
      end
      return item.wrapper
    end,
    __newindex = function(_, k, v)
      if type(k) == "string" then check("agent", k) end
      impl[k] = v
    end,
    __tostring = function() return "agent service view" end,
  })
  agent_views[impl] = p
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
  p = setmetatable({}, {
    __index = function(_, k)
      -- A provider's __index may run arbitrary Lua. Check before resolving it, not only
      -- when the bound function is called.
      if type(k) == "string" then check(name, k) end
      local v = current(name)[k]
      if type(v) ~= "function" then return v end
      local b = bound[k]
      if not b then
        -- resolved again at call time: a method reference kept across a provider change
        -- still reaches the live implementation
        b = function(_, ...)
          check(name, k)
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
return make_proxy, function(f) resolve = f end, agent_view
"#;

/// Read service contracts without inferring them from any provider implementation.
pub(crate) fn parse_contracts(value: Value) -> mlua::Result<BTreeMap<String, ServiceContract>> {
    let Value::Table(contracts) = value else {
        return Err(mlua::Error::runtime("service contracts must be a table"));
    };
    let mut out = BTreeMap::new();
    for entry in contracts.pairs::<String, Table>() {
        let (name, contract) = entry?;
        if name.is_empty() {
            return Err(mlua::Error::runtime("service contract name is empty"));
        }
        for key in contract.clone().pairs::<String, Value>() {
            let (key, _) = key?;
            if key != "required" && key != "optional" {
                return Err(mlua::Error::runtime(format!("service `{name}` contract has unknown field `{key}`")));
            }
        }
        let list = |key: &str| -> mlua::Result<Vec<String>> {
            let value: Value = contract.get(key)?;
            match value {
                Value::Nil => Ok(vec![]),
                Value::Table(t) => {
                    let count = t.clone().pairs::<Value, Value>().count();
                    let methods = t.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?;
                    if count != methods.len() {
                        return Err(mlua::Error::runtime(format!(
                            "service `{name}` contract `{key}` must be a dense list"
                        )));
                    }
                    Ok(methods)
                }
                _ => Err(mlua::Error::runtime(format!("service `{name}` contract `{key}` must be a list"))),
            }
        };
        let required = list("required")?;
        let optional = list("optional")?;
        let mut seen = BTreeSet::new();
        for method in required.iter().chain(&optional) {
            if method.is_empty() || !seen.insert(method) {
                return Err(mlua::Error::runtime(format!(
                    "service `{name}` contract has empty or duplicate method `{method}`"
                )));
            }
        }
        out.insert(name, ServiceContract { required, optional });
    }
    Ok(out)
}

impl Kernel {
    pub(crate) fn service_available(&self, name: &str) -> bool {
        self.st().services.get(name).is_some_and(|entries| entries.iter().any(|entry| !entry.lifetime.is_cancelled()))
    }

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
        let contracts = parse_contracts(Value::Table(contracts))?;
        let mut st = self.st();
        if !st.services.is_empty() || !st.contracts.is_empty() {
            return Err(mlua::Error::runtime("service contracts must be installed before services"));
        }
        st.contracts = contracts;
        Ok(())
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
                .and_then(|entries| entries.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
                .map(|entry| entry.contract.clone());
            let same = |one: &ServiceContract, two: &ServiceContract| {
                one.required.iter().collect::<BTreeSet<_>>() == two.required.iter().collect::<BTreeSet<_>>()
                    && one.optional.iter().collect::<BTreeSet<_>>() == two.optional.iter().collect::<BTreeSet<_>>()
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
        if let Some(exports) = &options.exports {
            exports.validate_contract(&contract)?;
        }
        // Table::get performs Lua indexing, including __index. Do not hold the kernel lock:
        // an __index function may call back into the kernel.
        let validate = || -> mlua::Result<()> {
            let Value::Table(table) = &value else {
                return Err(mlua::Error::runtime(format!("service `{name}` must be a table")));
            };
            for method in &contract.required {
                if !matches!(table.get::<Value>(method.as_str())?, Value::Function(_)) {
                    return Err(mlua::Error::runtime(format!(
                        "service `{name}` requires method `{method}` (function)"
                    )));
                }
            }
            for method in &contract.optional {
                if !matches!(table.get::<Value>(method.as_str())?, Value::Nil | Value::Function(_)) {
                    return Err(mlua::Error::runtime(format!(
                        "service `{name}` optional method `{method}` must be a function"
                    )));
                }
            }
            Ok(())
        };
        if let Err(e) = validate() {
            self.contract_problem(&plugin, name, Some(&e.to_string()));
            return Err(e);
        }
        self.contract_problem(&plugin, name, None);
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
                exports: options.exports,
            },
        );
        drop(st);
        self.watchers_follow(name);
        Ok(seq)
    }

    /// The services plugin `plugin` called `ctx:provide` for since its latest apply, including
    /// ones refused for not being declared in `provide`.
    pub fn provided(&self, plugin: &str) -> Vec<String> {
        self.st().provided.get(plugin).cloned().unwrap_or_default()
    }

    pub fn service(&self, name: &str) -> Option<Value> {
        self.st()
            .services
            .get(name)
            .and_then(|v| v.iter().rev().find(|entry| !entry.lifetime.is_cancelled()))
            .map(|e| e.value.clone())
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
            Some(_) => self.0.make_proxy.call((name, caller)),
            None => Ok(Value::Nil),
        }
    }

    /// A provider-specific, unbound service view. Agent methods retain the VM barrier even
    /// when callers cache the view or a method across a later transaction failure.
    pub fn service_view(&self, name: &str) -> mlua::Result<Value> {
        match self.service(name) {
            Some(Value::Table(table)) if name == "agent" => self.0.agent_view.call(table),
            Some(value) => Ok(value),
            None => Ok(Value::Nil),
        }
    }
}
