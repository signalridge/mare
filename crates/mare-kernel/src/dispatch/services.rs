//! The service registry: provide / inject and the proxy prelude that resolves on every access.

use mlua::Value;

use crate::{Kernel, Origin, ServiceEntry};

pub(crate) const PRELUDE: &str = r#"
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
    pub(crate) fn service_available(&self, name: &str) -> bool {
        self.st().services.get(name).map(|v| !v.is_empty()).unwrap_or(false)
    }

    /// Register a service. The stack is ordered by origin priority (builtin < package < user <
    /// project, then load order) — not by apply order — so a user override always wins, even
    /// when the builtin it shadows is applied later or reloaded.
    pub fn provide(&self, ctx: u64, name: &str, value: Value) -> mlua::Result<()> {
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
        if plugin != "<root>"
            && let Some(d) = st.defs.iter().find(|d| d.name == plugin)
            && !d.provide.iter().any(|p| p == name)
        {
            return Err(mlua::Error::runtime(format!(
                "plugin `{plugin}` provides `{name}` but does not declare it in `provide`"
            )));
        }
        let seq = st.next_id;
        st.next_id += 1;
        let v = st.services.entry(name.to_string()).or_default();
        let pos = v.iter().position(|e| e.rank > rank).unwrap_or(v.len());
        v.insert(pos, ServiceEntry { ctx, seq, rank, value });
        drop(st);
        // `ctx:with_service` callbacks follow the new top provider
        self.watchers_follow(name);
        Ok(())
    }

    /// The services plugin `plugin` called `ctx:provide` for since its latest apply, including
    /// ones refused for not being declared in `provide`.
    pub fn provided(&self, plugin: &str) -> Vec<String> {
        self.st().provided.get(plugin).cloned().unwrap_or_default()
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
}
