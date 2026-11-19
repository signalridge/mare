-- Ported from cordis packages/core/src/reflect.ts (MIT, (c) Shigma)
local proto = require("cordis.proto")
local class = require("cordis.class").class
local symbols = require("cordis.symbols")
local S = symbols.symbols
local trace = require("cordis.trace")
local errors = require("cordis.error")
local future = require("cordis.future")
local Future = future.Future
local Set = require("cordis.ordered").Set
local injectIndex = require("cordis.inject_index")
local resolveEpoch = require("cordis.resolve_epoch")

local get, set, has = proto.get, proto.set, proto.has
local getTraceable = trace.getTraceable

local M = {}

local FiberState -- resolved lazily (fiber.lua requires this module's users)
local function state()
  FiberState = FiberState or require("cordis.fiber").FiberState
  return FiberState
end

-- An access creates this placeholder before its outcome is known.
local function createAccessError(message)
  return { message = message, placeholder = true }
end

-- Construct the error raised by a failed access from its placeholder.
local function enhanceAccessError(placeholder)
  return errors.Error.new(placeholder.message)
end

-- - is a symbol (or not a string)
-- - is a number string (0, 1, 2, ...)
-- - starts with `_`
-- (deviation D7: the JS reserved words `then` and `prototype` are not special)
local function isSpecialProperty(prop)
  if type(prop) ~= "string" then
    return true
  end
  -- P5: the first byte decides without building a substring; only a property that can start a
  -- number (a digit, a sign, a dot or a space, which tonumber skips) is converted
  local b = string.byte(prop, 1)
  if b == 95 then -- "_"
    return true
  end
  if b == nil or not ((b >= 48 and b <= 57) or b == 45 or b == 43 or b == 46 or b == 32 or (b >= 9 and b <= 13)) then
    return false
  end
  local n = math.tointeger(tonumber(prop))
  return n ~= nil and tostring(n) == prop
end
M.isSpecialProperty = isSpecialProperty

local function rethrow(e, placeholder)
  if rawequal(e, placeholder) then
    error(enhanceAccessError(e), 0)
  end
  error(e, 0)
end

-- Resolve an access to service `name` from the def site `ctx` by walking up its fibers.
-- `fiber` is the fiber whose `inject` admits the access, and `impl` is the impl the access reaches.
-- - `{ impl }`: a fiber provides the impl itself in the same isolation.
-- - `{ fiber, impl }`: the impl comes from the committed view of `fiber`.
-- - `{ fiber }`: `fiber` declares the service but is inactive.
-- - `nil`: no fiber declares the service, or the walk reaches a context that isolates `name` again.
function M.locate(ctx, name)
  local key = ctx[S.isolate][name]
  local tbl = ctx[S.isolate]
  local fiber = ctx.fiber
  while true do
    local impl
    for provision in fiber.provisions:pairs() do
      if provision.name == name and provision.ctx[S.isolate][name] == key then
        impl = provision
      end
    end
    if impl then
      return { impl = impl }
    end
    while not rawequal(tbl, fiber.ctx[S.isolate]) do
      if tbl == nil or proto.hasOwn(tbl, name) then
        return nil
      end
      tbl = proto.getPrototypeOf(tbl)
    end
    impl = fiber.committed and fiber.committed[name]
    if impl or has(fiber.inject, name) then
      return { fiber = fiber, impl = impl }
    end
    if not fiber.runtime then
      return nil
    end
    fiber = fiber.parent.fiber
  end
end
local locate = M.locate

-- P6: the provision a property read through a context resolved to, per reader
-- (`ctx`, weak) and property: { target, epoch, hooks, impl }. Reused while the
-- resolution epoch is unchanged (cordis/resolve_epoch.lua lists what bumps it)
-- and no `internal/get` listener exists; the value is read from the provision
-- and the traceable made per read. An entry holds nothing strongly (weak
-- values): a provision gone from the store, the fibers and every committed set
-- is not kept alive by a reader that read it.
local resolved = setmetatable({}, { __mode = "k" })
local WEAK_VALUES = { __mode = "v" }

local function emitInternalProvide(ctx, name, value)
  local target = ctx
  while proto.isProxy(target) do
    target = proto.proxyTarget(target)
  end
  if not has(target, "events") then
    return
  end
  local events = get(target, "events", ctx)
  local hooks = events and events._hooks["internal/provide"]
  if hooks and #hooks > 0 then
    events:emit(ctx, "internal/provide", name, value)
  end
end

M.handler = {
  get = function(target, prop, ctx)
    -- P6: a remembered read first (only a non-special property is ever remembered)
    local byProp = resolved[ctx]
    local hit = byProp and byProp[prop]
    local impl = hit and hit[4]
    if impl and hit[2] == resolveEpoch.n and rawequal(hit[1], target) then
      local hooks = hit[3]["internal/get"]
      if hooks == nil or #hooks == 0 then
        return getTraceable(ctx, impl.value)
      end
    end
    if isSpecialProperty(prop) then
      return get(target, prop, ctx)
    end
    -- the state this read sees; it is remembered only if nothing changed while resolving
    local epoch = resolveEpoch.n
    if has(target, prop) then
      return getTraceable(ctx, get(target, prop, ctx))
    end

    local err = createAccessError(string.format('cannot get property "%s" without inject', prop))

    -- P1 (performance, same semantics): an accessor (mixins such as `emit`, `waterfall`) is
    -- called without building a closure for the pcall
    local def = target.reflect.props[prop]
    if def and def.type == "accessor" then
      local ok, result = pcall(def.get, ctx, ctx[S.receiver], err)
      if not ok then
        rethrow(result, err)
      end
      return result
    end

    local ok, result = pcall(function()
      -- a fiber-less def site cannot declare `inject` at all, so it keeps the unchecked root access.
      local defSite = ctx[S.shadow] or ctx
      if not defSite.fiber.runtime then
        return ctx.reflect:get(prop, false)
      end
      local allHooks = ctx.events._hooks
      local function fallback()
        local r = locate(defSite, prop)
        if not r then
          error(err, 0)
        end
        if r.impl then
          -- P6: remember what the read resolved to (only from the plain lookup, never from an
          -- `internal/get` listener's answer)
          if resolveEpoch.n == epoch then
            byProp = resolved[ctx]
            if not byProp then
              byProp = {}
              resolved[ctx] = byProp
            end
            byProp[prop] = setmetatable({ target, epoch, allHooks, r.impl }, WEAK_VALUES)
          end
          return getTraceable(ctx, r.impl.value)
        end
        err.message = string.format('cannot get required service "%s" in inactive context', prop)
        error(err, 0)
      end
      -- P1: with no `internal/get` listener the waterfall's result is the fallback's (an
      -- internal event is never dispatched to `internal/dispatch`), so it is called directly
      local hooks = allHooks["internal/get"]
      if hooks == nil or #hooks == 0 then
        return fallback()
      end
      return ctx.events:waterfall("internal/get", ctx, prop, err, fallback)
    end)
    if not ok then
      rethrow(result, err)
    end
    return result
  end,

  set = function(target, prop, value, ctx)
    if isSpecialProperty(prop) then
      return set(target, prop, value, ctx)
    end

    local err = createAccessError(string.format('cannot set property "%s" without provide', prop))
    local def = target.reflect.props[prop]
    if not def then
      if not ctx.fiber.runtime then
        emitInternalProvide(ctx, prop, value)
        return set(target, prop, value, ctx)
      end
      error(enhanceAccessError(err), 0)
    end

    local ok, result = pcall(function()
      if def.type == "accessor" then
        if not def.set then
          return false
        end
        return def.set(ctx, value, ctx[S.receiver], err)
      end
      return ctx.events:waterfall("internal/set", ctx, prop, value, err, function()
        return ctx.reflect:set(prop, value, err)
      end)
    end)
    if not ok then
      rethrow(result, err)
    end
    return result
  end,

  has = function(target, prop)
    if isSpecialProperty(prop) then
      return has(target, prop)
    end
    if has(target, prop) then
      return true
    end
    return target.reflect.props[prop] ~= nil
  end,
}

local ReflectService = class("ReflectService")
M.ReflectService = ReflectService

function ReflectService:constructor(ctx)
  self.ctx = ctx
  self.store = {}
  self.props = {}
  self._implCounter = 0
  rawset(self, S.tracker, { property = "ctx", noShadow = true })

  self:mixin("reflect", { "get", "set", "provide", "accessor", "mixin" })
  self:mixin("fiber", { "runtime", "effect" })
  self:mixin("registry", { "inject", "use", "plugin" })
  self:mixin("events", { "on", "once", "parallel", "emit", "serial", "bail", "waterfall" })
end

function ReflectService:get(name, strict)
  if strict == nil then
    strict = true
  end
  local impl = self:_getImpl(name, strict)
  return getTraceable(self.ctx, impl and impl.value)
end

function ReflectService:_getImpl(name, strict)
  if strict == nil then
    strict = true
  end
  local key = self.ctx[S.isolate][name]
  local impl = key and self.store[key]
  if not impl then
    return nil
  end
  if strict and impl.ctx.fiber.state ~= state().ACTIVE then
    return nil
  end
  return impl
end

function ReflectService:set(name, value)
  local key = self.ctx[S.isolate][name]
  local impl = key and self.store[key]
  if not impl then
    error(errors.Error.new(string.format('cannot set property "%s" without provide', name)), 0)
  end
  if impl.ctx.fiber ~= self.ctx.fiber then
    error(errors.Error.new(string.format('cannot set property "%s" in multiple fibers', name)), 0)
  end
  emitInternalProvide(self.ctx, name, value)
  impl.value = value
  return true
end

local function label(fmt, name)
  if type(name) == "string" then
    return string.format(fmt, string.format("%q", name))
  end
  return string.format(fmt, tostring(name))
end

function ReflectService:provide(name, value, check)
  local this = self
  local ctx = self.ctx
  return ctx.fiber:effect(function()
    emitInternalProvide(ctx, name, value)
    local props = this.props
    if not props[name] then
      props[name] = { type = "service" }
    elseif props[name].type ~= "service" then
      error(errors.Error.new(string.format('property "%s" is already declared as %s', name, props[name].type)), 0)
    end
    props[name] = { type = "service" }

    local rootIsolate = ctx[S.root][S.isolate]
    if rootIsolate[name] == nil then
      rootIsolate[name] = symbols.symbol(name)
    end
    local key = ctx[S.isolate][name]
    local impl = {
      uid = this._implCounter + 1,
      name = name,
      value = value,
      ctx = ctx,
      check = check,
      isolate = key,
      dependents = Set.new(),
    }
    this._implCounter = impl.uid
    if this.store[key] then
      error(
        errors.Error.new(
          string.format('service "%s" has been registered at <%s>', name, this.store[key].ctx.fiber.name)
        ),
        0
      )
    end
    this.store[key] = impl
    ctx.fiber.provisions:add(impl)
    resolveEpoch.bump() -- P6: `locate` reads provisions
    if ctx.fiber.state == state().ACTIVE then
      this:notify({ name })
    end
    return future.internal(function()
      if this.store[impl.isolate] == impl then
        this.store[impl.isolate] = nil
      end
      ctx:isolate(name, impl.isolate).reflect:notify({ name })
      -- Retired bindings cannot gain new dependents. Wait only for their
      -- cleanup, even if a fiber has left the registry or starts a new load.
      -- Yield even without direct dependents so child cleanup can still
      -- access the inherited service before its provision is removed.
      local host = ctx.host
      local released, release = Future.withResolvers(host)
      impl.release = release
      if impl.dependents:size() == 0 then
        release()
      end
      return released
        :_next(function()
          -- one hop, so that child cleanup started meanwhile still sees the service
          return future.hop(host)
        end)
        :_next(function()
          impl.release = nil
          -- ensure self access before dependencies cleanup
          ctx.fiber.provisions:delete(impl)
          resolveEpoch.bump() -- P6
        end)
    end)
  end, label("ctx.provide(%s)", name))
end

function ReflectService:notify(names, filter)
  -- P2: no names, nothing to notify
  if #names == 0 then
    return
  end
  local this = self
  filter = filter or function(ctx, name)
    return ctx[S.isolate][name] == this.ctx[S.isolate][name]
  end
  -- P2: the walk (in upstream order) only when some fiber injects one of the
  -- names, and only those fibers are checked (cordis/inject_index.lua)
  if injectIndex.any(names) then
    for _, runtime in ipairs(self.ctx.registry:values()) do
      for _, fiber in ipairs(runtime.fibers:values()) do
        if injectIndex.injects(fiber, names) then
          local hasUpdate = false
          for _, name in ipairs(names) do
            if has(fiber.inject, name) and filter(fiber.ctx, name) then
              hasUpdate = true
              fiber:_checkImpl(name)
            end
          end
          if hasUpdate then
            fiber:_refresh()
          end
        end
      end
    end
  end
  for _, name in ipairs(names) do
    local thisArg = proto.create(self.ctx)
    thisArg[S.filter] = function(_, target)
      return filter(target, name)
    end
    local impl = self:_getImpl(name, false)
    self.ctx.events:emit(thisArg, "internal/service", name, impl and impl.value)
  end
end

function ReflectService:accessor(name, options)
  local this = self
  return self.ctx.fiber:effect(function()
    emitInternalProvide(this.ctx, name, options)
    if this.props[name] then
      error(errors.Error.new(string.format('property "%s" is already declared as %s', name, this.props[name].type)), 0)
    end
    this.props[name] = { type = "accessor", get = options.get, set = options.set }
    return future.internal(function()
      this.props[name] = nil
    end)
  end, label("ctx.accessor(%s)", name))
end

function ReflectService:mixin(source, mixins)
  local this = self
  local Iter = require("cordis.fiber")
  return self.ctx.fiber:effect(
    Iter.iter(function(yield)
      local entries = {}
      if mixins[1] ~= nil then
        for i, key in ipairs(mixins) do
          entries[i] = { key, key }
        end
      elseif proto.is(mixins) then
        entries = proto.entries(mixins)
      else
        for k, v in pairs(mixins) do
          entries[#entries + 1] = { k, v }
        end
        table.sort(entries, function(a, b)
          return tostring(a[1]) < tostring(b[1])
        end)
      end
      -- `ctx[source]` as upstream (reflect.ts:286-289): a non-string,
      -- non-symbol source is converted like a JS property key, so an object
      -- source reads the property "[object Object]"
      local key = source
      if type(source) ~= "string" and not symbols.isSymbol(source) then
        key = "[object Object]"
      end
      local function getTarget(ctx)
        return ctx[key]
      end
      for _, entry in ipairs(entries) do
        local key, alias = entry[1], entry[2]
        yield(this:accessor(alias, {
          get = function(ctx, receiver)
            local service = getTarget(ctx)
            if service == nil then
              return service
            end
            local mixin = receiver and trace.withProps(receiver, service) or service
            local value = get(service, key, mixin)
            if not proto.callable(value) or symbols.isSymbol(value) then
              return value
            end
            -- bound method (deviation D2): the receiver passed by the caller is replaced
            return function(_, ...)
              return value(mixin or service, ...)
            end
          end,
          set = function(ctx, value, receiver)
            local service = getTarget(ctx)
            local mixin = receiver and trace.withProps(receiver, service) or service
            return set(service, key, value, mixin)
          end,
        }))
      end
    end),
    label("ctx.mixin(%s)", source)
  )
end

function ReflectService:trace(value)
  return getTraceable(self.ctx, value)
end

function ReflectService:bind(callback)
  local this = self
  local function traced(...)
    local n = select("#", ...)
    local args = { ... }
    for i = 1, n do
      args[i] = this:trace(args[i])
    end
    return table.unpack(args, 1, n)
  end
  if future.AsyncFunction.is(callback) then
    local fn = callback.fn
    return future.async(function(...)
      return fn(traced(...))
    end)
  end
  return proto.proxy(callback, {
    apply = function(target, _, ...)
      return proto.apply(target, target, traced(...))
    end,
  })
end

return M
