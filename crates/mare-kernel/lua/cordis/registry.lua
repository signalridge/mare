-- Ported from cordis packages/core/src/registry.ts (MIT, (c) Shigma)
local proto = require("cordis.proto")
local classlib = require("cordis.class")
local class = classlib.class
local symbols = require("cordis.symbols")
local S = symbols.symbols
local errors = require("cordis.error")
local trace = require("cordis.trace")
local Map = require("cordis.ordered").Map
local DisposableList = require("cordis.list")
local injectIndex = require("cordis.inject_index")

local M = {}

local function isApplicable(object)
  return type(object) == "table" and not classlib.isClass(object) and proto.callable(proto.get(object, "apply", object))
end

local function jsTypeof(x)
  local t = type(x)
  if t == "nil" then
    return "undefined"
  end
  if t == "table" then
    return proto.callable(x) and "function" or "object"
  end
  return t
end

local function invalid(component)
  return errors.Error.new(
    'invalid component, expect function or object with an "apply" method, received ' .. jsTypeof(component)
  )
end

-- Inject ------------------------------------------------------------------------

local Inject = {}
M.Inject = Inject

local function isSequence(t)
  return type(t) == "table" and not proto.is(t) and t[1] ~= nil
end

---`Inject.resolve(inject, result)`: name -> config (`cordis.null` for none),
---in declaration order (a plain-table dict is ordered by key).
function Inject.resolve(inject, result)
  result = result or proto.create(nil)
  if not inject or rawequal(inject, symbols.null) then
    return result
  end
  if isSequence(inject) then
    for _, name in ipairs(inject) do
      result[name] = symbols.null
    end
  elseif proto.is(inject) then
    if proto.has(inject, S.checkProto) then
      proto.assign(result, Inject.resolve(proto.getPrototypeOf(inject)))
    end
    for _, name in ipairs(proto.ownKeys(inject)) do
      if type(name) == "string" then
        local v = proto.getOwn(inject, name)
        result[name] = v == nil and symbols.null or v
      end
    end
  else
    local names = {}
    for k in pairs(inject) do
      if type(k) == "string" then
        names[#names + 1] = k
      end
    end
    table.sort(names)
    for _, name in ipairs(names) do
      result[name] = inject[name]
    end
  end
  return result
end

---`@Inject(name, config)` on a class (called as a function).
function Inject.class(cls, name, config)
  if rawget(cls, "inject") == nil or not proto.is(rawget(cls, "inject")) then
    local parent = rawget(cls, "super")
    local base = parent and parent.inject
    if base ~= nil and not proto.is(base) then
      base = Inject.resolve(base)
    end
    local inject = proto.create(base)
    -- an inject declared as a plain table before the decorator keeps its entries
    local own = rawget(cls, "inject")
    if own then
      proto.assign(inject, Inject.resolve(own))
    end
    proto.defineOwn(inject, S.checkProto, true)
    rawset(cls, "inject", inject)
  end
  cls.inject[name] = config == nil and symbols.null or config
end

-- the dependencies declared on a method, shared by every `@Inject` on it
-- (registry.ts:30: `value[symbols.decorator].inject`)
local methodInjects = setmetatable({}, { __mode = "k" })

---`@Inject(name, config)` on a class method. Declarations on one method merge
---their dependencies; each declaration adds one initializer, as upstream.
function Inject.method(cls, methodName, deps)
  local value = cls[methodName]
  local inject = methodInjects[value]
  if not inject then
    inject = proto.create(nil)
    methodInjects[value] = inject
  end
  Inject.resolve(deps, inject)
  -- runs on every instance once it is constructed (decorator.addInitializer)
  local initializers = rawget(cls, "__initializers") or {}
  rawset(cls, "__initializers", initializers)
  initializers[#initializers + 1] = function(self)
    local hooks = rawget(self, S.initHooks) or {}
    rawset(self, S.initHooks, hooks)
    hooks[#hooks + 1] = function()
      local tracker = proto.get(self, S.tracker, self)
      local property = tracker and tracker.property
      self.ctx:inject(inject, function(ctx)
        local receiver = self
        if property then
          receiver = trace.withProps(self, { [property] = ctx })
        end
        return value(receiver)
      end)
    end
  end
end

---The init hooks of a component instance (fiber.ts:158-163): the initializers
---of its class chain run first (base class first), for any class.
function M.initHooks(instance)
  local cls = type(instance) == "table" and classlib.classOf(classlib.unwrap and classlib.unwrap(instance) or instance)
  if cls then
    local chain = {}
    local c = cls
    while c do
      table.insert(chain, 1, c)
      c = rawget(c, "super")
    end
    for _, k in ipairs(chain) do
      for _, init in ipairs(rawget(k, "__initializers") or {}) do
        init(instance)
      end
    end
  end
  return proto.get(instance, S.initHooks, instance)
end

setmetatable(Inject, {
  __call = function(_, cls, name, config)
    return Inject.class(cls, name, config)
  end,
})

-- RegistryService ---------------------------------------------------------------

local RegistryService = class("RegistryService")
M.RegistryService = RegistryService

function RegistryService:constructor(ctx)
  self.ctx = ctx
  self._counter = 0
  self._internal = Map.new()
  self._aliases = setmetatable({}, { __mode = "k" })
  rawset(self, S.tracker, { property = "ctx", noShadow = true })
end

RegistryService.__get.counter = function(self)
  self._counter = self._counter + 1
  return self._counter
end

RegistryService.__get.size = function(self)
  return self._internal:size()
end

local protoState = proto._state
local TRACEABLE_HANDLER = trace._TRACEABLE_HANDLER
local getmetatable = getmetatable
local rawget = rawget

local function unwrapRegistry(self)
  local s = protoState[self]
  if s and rawequal(s.handler, TRACEABLE_HANDLER) then
    local raw = s.target
    if rawequal(getmetatable(raw), RegistryService) then
      local tc = s.context
      local ctx = tc and tc.tracker and tc.tracker.property == "ctx" and tc.useSite or self.ctx
      return raw, ctx
    end
  elseif rawequal(getmetatable(self), RegistryService) then
    return self, rawget(self, "ctx")
  end
  return self, self.ctx
end

function RegistryService:resolve(component)
  -- component.apply may throw
  local ok, result = pcall(function()
    if classlib.isClass(component) or type(component) == "function" then
      return component
    end
    if type(component) == "table" and proto.callable(component) then
      return component
    end
    if isApplicable(component) then
      return component.apply
    end
  end)
  if ok then
    return result
  end
end

local function resolveWith(self, raw, component)
  if rawequal(getmetatable(raw), RegistryService) and rawget(raw, "resolve") == nil then
    return RegistryService.resolve(self, component)
  end
  return self:resolve(component)
end

local function forwardWith(self, raw, component)
  if rawequal(getmetatable(raw), RegistryService) and rawget(raw, "_forward") == nil then
    return RegistryService._forward(self, component)
  end
  return self:_forward(component)
end

function RegistryService:_forward(component)
  local raw = unwrapRegistry(self)
  local key = resolveWith(self, raw, component)
  local aliases = raw._aliases
  while key do
    local nxt = aliases[key]
    if not nxt then
      return key, component
    end
    component = nxt
    key = resolveWith(self, raw, nxt)
  end
end

function RegistryService:_create(callback, component)
  local raw = unwrapRegistry(self)
  local name = proto.get(component, "name", component)
  if name == "apply" or type(name) ~= "string" then
    name = nil
  end
  local runtime = {
    name = name,
    callback = callback,
    fibers = DisposableList.new(),
    Config = proto.get(component, "Config", component),
  }
  raw._internal:set(callback, runtime)
  return runtime
end

function RegistryService:get(component)
  local raw = unwrapRegistry(self)
  local key = forwardWith(self, raw, component)
  return key and raw._internal:get(key)
end

function RegistryService:has(component)
  local raw = unwrapRegistry(self)
  local key = forwardWith(self, raw, component)
  return key ~= nil and raw._internal:has(key)
end

function RegistryService:_unregister(runtime)
  local raw = unwrapRegistry(self)
  raw._internal:delete(runtime.callback)
end

function RegistryService:replace(oldComponent, newComponent)
  local raw = unwrapRegistry(self)
  local oldKey = forwardWith(self, raw, oldComponent)
  if not oldKey then
    error(invalid(oldComponent), 2)
  end
  local key = resolveWith(self, raw, newComponent)
  if not key then
    error(invalid(newComponent), 2)
  end

  local runtime = raw._internal:get(oldKey)
  local fibers = runtime and runtime.fibers:values() or {}
  if #fibers == 0 then
    -- `next` is an implementation of its own again
    raw._aliases[key] = nil
    if not rawequal(oldKey, key) then
      raw._internal:delete(oldKey)
      raw._aliases[oldKey] = newComponent
    end
    return fibers
  end

  local inject = Inject.resolve(proto.get(newComponent, "inject", newComponent))
  -- Re-resolve after user-code `inject` getter in case it mutated the registry.
  oldKey = forwardWith(self, raw, oldComponent)
  if not oldKey then
    error(invalid(oldComponent), 2)
  end
  key = resolveWith(self, raw, newComponent)
  if not key then
    error(invalid(newComponent), 2)
  end
  runtime = raw._internal:get(oldKey)
  fibers = runtime and runtime.fibers:values() or {}
  local target = raw._internal:get(key)

  local targetName, targetConfig
  if #fibers > 0 and not target then
    targetName = proto.get(newComponent, "name", newComponent)
    if targetName == "apply" or type(targetName) ~= "string" then
      targetName = nil
    end
    targetConfig = proto.get(newComponent, "Config", newComponent)
    -- Re-resolve after user-code `name` / `Config` getters before mutating registry state.
    oldKey = forwardWith(self, raw, oldComponent)
    if not oldKey then
      error(invalid(oldComponent), 2)
    end
    key = resolveWith(self, raw, newComponent)
    if not key then
      error(invalid(newComponent), 2)
    end
    runtime = raw._internal:get(oldKey)
    fibers = runtime and runtime.fibers:values() or {}
    target = raw._internal:get(key)
  end

  -- `next` is an implementation of its own again
  raw._aliases[key] = nil
  if not rawequal(oldKey, key) then
    raw._internal:delete(oldKey)
    raw._aliases[oldKey] = newComponent
  end

  if #fibers == 0 then
    return fibers
  end
  if not target then
    target = {
      name = targetName,
      callback = key,
      fibers = DisposableList.new(),
      Config = targetConfig,
    }
    raw._internal:set(key, target)
  end

  local expectedSeq = {}
  for i, fiber in ipairs(fibers) do
    if fiber.uid ~= nil and fiber.runtime ~= target then
      fiber._remove()
      fiber._remove = target.fibers:push(fiber)
      fiber.runtime = target
      injectIndex.set(fiber, fiber.inject)
    end
    expectedSeq[i] = fiber._replaceSeq
  end

  local errs
  for i, fiber in ipairs(fibers) do
    if fiber.uid ~= nil and fiber.runtime == target and fiber._replaceSeq == expectedSeq[i] then
      local ok, err = pcall(fiber._replace, fiber, target, inject)
      if not ok then
        errs = errs or {}
        errs[#errs + 1] = err == nil and symbols.null or err
      end
    end
  end
  if errs then
    if #errs == 1 then
      if rawequal(errs[1], symbols.null) then
        error(nil, 0)
      end
      error(errs[1], 0)
    else
      error(errors.AggregateError.new(errs, "one or more observers failed"), 0)
    end
  end
  return fibers
end

function RegistryService:keys()
  local raw = unwrapRegistry(self)
  return raw._internal:keys()
end

function RegistryService:values()
  local raw = unwrapRegistry(self)
  return raw._internal:values()
end

function RegistryService:entries()
  local raw = unwrapRegistry(self)
  return raw._internal:entries()
end

function RegistryService:forEach(callback)
  local raw = unwrapRegistry(self)
  return raw._internal:forEach(callback)
end

function RegistryService:inject(inject, callback)
  local raw = unwrapRegistry(self)
  local opts = { inject = inject, apply = callback }
  if rawequal(getmetatable(raw), RegistryService) and rawget(raw, "use") == nil then
    return RegistryService.use(self, opts)
  end
  return self:use(opts)
end

local function normalizeUseOptions(options)
  local opts = {}
  if type(options) == "table" then
    for k, v in pairs(options) do
      opts[k] = v
    end
  end
  if opts.getOuterStack == nil then
    opts.getOuterStack = trace.buildOuterStack()
  end
  return opts
end

---@deprecated Use `registry:use()` instead.
function RegistryService:plugin(component, config, options)
  local raw = unwrapRegistry(self)
  local opts = normalizeUseOptions(options)
  if rawequal(getmetatable(raw), RegistryService) and rawget(raw, "use") == nil then
    return RegistryService.use(self, component, config, opts)
  end
  return self:use(component, config, opts)
end

function RegistryService:use(component, config, options)
  local opts = normalizeUseOptions(options)
  local raw, ctx = unwrapRegistry(self)
  -- check if it's a valid component
  local callback, target = forwardWith(self, raw, component)
  if not callback then
    error(invalid(component), 2)
  end
  ctx.fiber:assertActive()

  local runtime = raw._internal:get(callback)
  local created = false
  if not runtime then
    runtime = raw:_create(callback, target)
    created = true
  end
  local Fiber = require("cordis.fiber").Fiber
  local ok, result = pcall(function()
    return Fiber.new(ctx, config, Inject.resolve(proto.get(target, "inject", target)), runtime, opts)
  end)
  if not ok then
    if created and runtime.fibers:length() == 0 and rawequal(raw._internal:get(callback), runtime) then
      raw:_unregister(runtime)
    end
    error(result, 0)
  end
  return result
end

return M
