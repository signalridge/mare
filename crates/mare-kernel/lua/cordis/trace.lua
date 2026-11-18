-- Ported from cordis packages/core/src/utils.ts (`:86-298`) (MIT, (c) Shigma)
--
-- Traceable services: a service value carrying a tracker is wrapped in a proxy
-- that remembers the context it was reached from (deviation D3).
local proto = require("cordis.proto")
local class = require("cordis.class")
local symbols = require("cordis.symbols")
local S = symbols.symbols
local errors = require("cordis.error")

local M = {}

local get, set, has = proto.get, proto.set, proto.has
-- the metatable of every proto object (proto.lua creates each one with its state)
local OBJ = proto.OBJ

local function isObject(value)
  local t = type(value)
  return (t == "table" and not symbols.isSymbol(value) and value ~= symbols.null) or t == "function"
end
M.isObject = isObject

-- (deviation D4) a component is a constructor when it is a cordis.class
function M.isConstructor(fn)
  return class.isClass(fn)
end

local classLookup = class.lookup
local SHADOW, TRACKER, NULL = S.shadow, S.tracker, symbols.null
local ORIGINAL, CALLER = S.original, S.caller

function M.getTraceable(ctx, value)
  if type(value) ~= "table" then
    return value
  end
  -- P7: a plain table or a class instance keeps its own fields in the table itself, where
  -- `proto.hasOwn` and `proto.get` read them (a class instance's inherited fields through its
  -- class chain), so they are read directly; proto objects, symbols and null take the general path
  local mt = getmetatable(value)
  if mt == nil then
    -- no metatable: indexing reads the table's own fields
    if value[SHADOW] ~= nil then
      return proto.getPrototypeOf(value)
    end
    local tracker = value[TRACKER]
    if not tracker then
      return value
    end
    return M.createTraceable(ctx, value, tracker)
  end
  -- (the null comparison is the one isObject makes: a class may define __eq)
  if type(mt) == "table" and mt ~= OBJ and rawget(mt, "__class") == true and value ~= NULL then
    if rawget(value, SHADOW) ~= nil then
      return proto.getPrototypeOf(value)
    end
    local tracker = rawget(value, TRACKER)
    if tracker == nil then
      tracker = classLookup(mt, TRACKER, value)
    end
    if not tracker then
      return value
    end
    return M.createTraceable(ctx, value, tracker)
  end
  if not isObject(value) then
    return value
  end
  if proto.hasOwn(value, S.shadow) then
    return proto.getPrototypeOf(value)
  end
  local tracker = get(value, S.tracker, value)
  if not tracker then
    return value
  end
  return M.createTraceable(ctx, value, tracker)
end

local function withProps(target, props)
  if not props then
    return target
  end
  return proto.proxy(target, {
    get = function(t, prop, receiver)
      if has(props, prop) and prop ~= "constructor" then
        return get(props, prop, receiver)
      end
      return get(t, prop, receiver)
    end,
    set = function(t, prop, value, receiver)
      if has(props, prop) and prop ~= "constructor" then
        return set(props, prop, value, receiver)
      end
      return set(t, prop, value, receiver)
    end,
  })
end
M.withProps = withProps

local function withProp(target, prop, value)
  local props = proto.create(nil)
  proto.defineOwn(props, prop, value)
  return withProps(target, props)
end
M.withProp = withProp

-- the plain (non-getter) value of `prop` along a class chain: per class its getter first, then its
-- member, then the parent class
local function classDataValue(cls, prop)
  local c = cls
  while c do
    local getters = rawget(c, "__get")
    if getters and rawget(getters, prop) then
      return nil, false
    end
    local cv = rawget(c, prop)
    if cv ~= nil then
      return cv, true
    end
    c = rawget(c, "super")
  end
  return nil, false
end

-- own or inherited plain (non-getter) value of `prop` on `target`
local function getDataValue(target, prop)
  -- P7: a class instance (the receiver of a service method) is read in place: its own field, then
  -- its class chain, as the loop below does for it
  local mt = type(target) == "table" and getmetatable(target)
  if type(mt) == "table" and mt ~= OBJ and rawget(mt, "__class") == true then
    local v = rawget(target, prop)
    if v ~= nil then
      return v, true
    end
    return classDataValue(mt, prop)
  end
  local cur = target
  while cur ~= nil do
    if proto.is(cur) then
      if proto.isProxy(cur) then
        -- a proxy without descriptor traps exposes its target's descriptors
        cur = proto.proxyTarget(cur)
      elseif proto.hasOwn(cur, prop) then
        return proto.getOwn(cur, prop), true
      else
        cur = proto.getPrototypeOf(cur)
      end
    elseif type(cur) == "table" then
      local v = rawget(cur, prop)
      if v ~= nil then
        return v, true
      end
      local cls = class.classOf(cur)
      if not cls then
        return nil, false
      end
      return classDataValue(cls, prop)
    else
      return nil, false
    end
  end
  return nil, false
end

local function createShadow(useSite, target, property, receiver)
  if not property then
    return receiver
  end
  local value = getDataValue(target, property)
  if not value then
    return receiver
  end
  local defSite = get(value, S.shadow, value) or value
  return withProp(receiver, property, useSite:extend({ [S.shadow] = defSite }))
end

-- the result of a traced call: upstream traces its single result; a Lua method
-- may return several values, the first is traced and the rest pass through
-- (deviation D2)
local function traceResults(ctx, first, ...)
  return M.getTraceable(ctx, first), ...
end

-- a traced method: calling it with the outer proxy as receiver substitutes
-- the shadow (deviation D2: the receiver is the first argument). A plain Lua
-- function stays a function (upstream's Proxy of a function is still
-- `typeof === "function"`; consumers check methods with `type(m) ==
-- "function"`); a callable table keeps its other properties through a proxy
local function createShadowMethod(ctx, value, outer, shadow)
  if type(value) == "function" then
    return function(thisArg, ...)
      if rawequal(thisArg, outer) then
        thisArg = shadow
      end
      return traceResults(ctx, value(thisArg, ...))
    end
  end
  return proto.proxy(value, {
    apply = function(target, _, thisArg, ...)
      if rawequal(thisArg, outer) then
        thisArg = shadow
      end
      return traceResults(ctx, proto.apply(target, thisArg, thisArg, ...))
    end,
  })
end

local function applyTraceable(receiver, value, ...)
  local invoke = get(value, S.invoke, value)
  if not invoke then
    return proto.apply(value, value, ...)
  end
  return invoke(receiver, ...)
end

-- `ctx` may be a shadow, i.e. a pair of:
-- - def site: where the accessing code was defined, governs service resolution
-- - use site: where the service is consumed, governs intercept, isolate and effects
-- P3: one traceable per (value, ctx, tracker). Upstream builds a new proxy on
-- every read; the proxy holds no state of its own beyond these three, so a
-- cached one behaves the same. Weak keys on both levels (ephemerons): the cache
-- keeps neither the value nor the context alive.
local traceables = setmetatable({}, { __mode = "k" })

local buildTraceable

function M.createTraceable(ctx, value, tracker)
  local byCtx = traceables[value]
  local hit = byCtx and byCtx[ctx]
  if hit and hit[1] == tracker then
    return hit[2]
  end
  local proxy = buildTraceable(ctx, value, tracker)
  if not byCtx then
    byCtx = setmetatable({}, { __mode = "k" })
    traceables[value] = byCtx
  end
  byCtx[ctx] = { tracker, proxy }
  return proxy
end

function buildTraceable(ctx, value, tracker)
  local defSite = get(ctx, S.shadow, ctx) or ctx
  local useSite = get(ctx, S.shadow, ctx) and proto.getPrototypeOf(ctx) or ctx
  -- P4: the shadow method of a data property, per receiver and name; reused while
  -- the method and the def site it shadows (the value of `tracker.property`) are
  -- unchanged. Upstream builds a shadow context and two proxies on every read.
  local methods = setmetatable({}, { __mode = "k" })
  -- P4: the use site's accessor table (`reflect.props`, one table for the life of
  -- the reflect service, so later accessors are still seen), read once instead of
  -- through the context proxy on every property read
  -- P4: the shadow of a receiver, reused while the def site it carries (the value
  -- of `tracker.property`) is unchanged; upstream builds a new shadow context and
  -- proxy on every getter read, write, method read and call
  local shadows = setmetatable({}, { __mode = "k" })
  local function shadowOf(target, receiver)
    if type(receiver) ~= "table" or not tracker.property then
      return createShadow(useSite, target, tracker.property, receiver)
    end
    local site = getDataValue(target, tracker.property)
    local hit = shadows[receiver]
    if hit and rawequal(hit[1], site) then
      return hit[2]
    end
    local shadow = createShadow(useSite, target, tracker.property, receiver)
    shadows[receiver] = { site, shadow }
    return shadow
  end
  local assocPrefix = tracker.associate and (tracker.associate .. ".")
  local assocProps
  -- P7: the associated key of the last property read (repeated reads of one method build it once;
  -- the props table is still read live)
  local lastProp, lastKey
  local function associated(prop)
    if not assocPrefix then
      return false
    end
    assocProps = assocProps or useSite.reflect.props
    if prop ~= lastProp then
      lastProp, lastKey = prop, assocPrefix .. prop
    end
    return assocProps[lastKey] ~= nil
  end
  -- the def site a method's shadow carries: the value of `tracker.property`. P7: an own field is
  -- what getDataValue returns first, so it is read raw (a proto object's raw table is empty)
  local function siteOf(target)
    local key = tracker.property
    if not key then
      return nil
    end
    local site = rawget(target, key)
    if site == nil then
      site = getDataValue(target, key)
    end
    return site
  end
  -- a new shadow method, remembered for the receiver and name (P4)
  local function newShadowMethod(target, receiver, prop, innerValue, site, byName)
    local method = createShadowMethod(useSite, innerValue, receiver, shadowOf(target, receiver))
    if not byName then
      byName = {}
      methods[receiver] = byName
    end
    byName[prop] = { innerValue, site, method }
    return method
  end
  local function shadowMethod(target, receiver, prop, innerValue)
    local site = siteOf(target)
    local byName = methods[receiver]
    local hit = byName and byName[prop]
    if hit and rawequal(hit[1], innerValue) and rawequal(hit[2], site) then
      return hit[3]
    end
    return newShadowMethod(target, receiver, prop, innerValue, site, byName)
  end
  local proxy
  proxy = proto.proxy(value, {
    get = function(target, prop, receiver)
      if prop == ORIGINAL then
        return target
      end
      if prop == CALLER then
        return defSite
      end
      if prop == tracker.property then
        return useSite
      end
      if type(prop) ~= "string" then
        return get(target, prop, receiver)
      end
      -- `ctx` rather than `useSite`, so that `ctx.foo.bar` and `ctx['foo.bar']`
      -- are governed by the same def site
      if assocPrefix and associated(prop) then
        return get(ctx, tracker.associate .. "." .. prop, withProp(ctx, S.receiver, receiver))
      end
      local shadow, innerValue
      local v, isData = getDataValue(target, prop)
      -- P7: a method that is a Lua function (the common case) goes straight to its shadow method;
      -- the general path below reaches the same branch (a function has no tracker, is callable
      -- and is not a symbol). The P4 hit is checked here (a function compares raw with `==`).
      if isData and type(v) == "function" and not tracker.noShadow and type(receiver) == "table" then
        local site = siteOf(target)
        local byName = methods[receiver]
        local hit = byName and byName[prop]
        if hit and hit[1] == v and rawequal(hit[2], site) then
          return hit[3]
        end
        return newShadowMethod(target, receiver, prop, v, site, byName)
      end
      if isData then
        innerValue = v
      else
        shadow = shadowOf(target, receiver)
        innerValue = get(target, prop, shadow)
      end
      local innerTracker = isObject(innerValue)
        and type(innerValue) ~= "function"
        and get(innerValue, S.tracker, innerValue)
      if innerTracker then
        return M.createTraceable(useSite, innerValue, innerTracker)
      elseif not tracker.noShadow and proto.callable(innerValue) and not symbols.isSymbol(innerValue) then
        if isData and type(receiver) == "table" then
          return shadowMethod(target, receiver, prop, innerValue)
        end
        shadow = shadow or shadowOf(target, receiver)
        return createShadowMethod(useSite, innerValue, receiver, shadow)
      else
        return innerValue
      end
    end,
    set = function(target, prop, v, receiver)
      if prop == ORIGINAL then
        return false
      end
      if prop == CALLER then
        return false
      end
      if prop == tracker.property then
        return false
      end
      if symbols.isSymbol(prop) or type(prop) ~= "string" then
        return set(target, prop, v, receiver)
      end
      if associated(prop) then
        return set(ctx, tracker.associate .. "." .. prop, v, withProp(ctx, S.receiver, receiver))
      end
      local shadow = shadowOf(target, receiver)
      return set(target, prop, v, shadow)
    end,
    apply = function(target, _, ...)
      local receiver = tracker.noShadow and proxy or shadowOf(target, proxy)
      return applyTraceable(receiver, target, ...)
    end,
  })
  return proxy
end

-- composeError / buildOuterStack (`:236-298`): best-effort long tracebacks (D9)

function M.buildOuterStack(offset)
  local tb = errors.traceback("", 3 + (offset or 0))
  return function()
    local lines = {}
    for line in tb:gmatch("[^\n]+") do
      if not line:match("^stack traceback:") and line ~= "" then
        lines[#lines + 1] = line
      end
    end
    return lines
  end
end

local function annotate(reason, getOuterStack)
  if type(reason) == "table" and not symbols.isSymbol(reason) then
    local cls = class.classOf(reason)
    local message = cls and rawget(reason, "message") or (not getmetatable(reason) and reason.message)
    if message ~= nil and rawget(reason, "outerStack") == nil then
      rawset(reason, "outerStack", getOuterStack())
    end
  end
  return reason
end

-- `composeError(callback, getOuterStack)`: run `callback(info)`; errors (and
-- rejections of a returned Future) carry the registration stack in
-- `outerStack`. String errors stay strings: wrapping them would change what
-- callers match on, so only error tables are annotated.
function M.composeError(callback, getOuterStack)
  getOuterStack = getOuterStack or M.buildOuterStack()
  local info = { offset = 1 }
  local ok, result = pcall(callback, info)
  if not ok then
    if type(result) == "table" then
      annotate(result, getOuterStack)
    end
    error(result, 0)
  end
  local future = require("cordis.future")
  if future.isThenable(result) then
    if not future.isFuture(result) then
      result = getmetatable(result).__future(result)
    end
    return result:_catch(function(reason)
      if type(reason) == "table" then
        annotate(reason, getOuterStack)
      end
      error(reason, 0)
    end)
  end
  return result
end

return M
