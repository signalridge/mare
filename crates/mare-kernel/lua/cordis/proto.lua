-- JS-like objects (deviations D3, D8): prototype chains, insertion-ordered own
-- keys, and proxies with get / set / has / apply traps.
--
-- An object is an empty Lua table whose state lives in a hidden side table, so
-- that every read and write passes through the metamethods. Plain Lua tables
-- and `cordis.class` instances take part in the same operations (`get`, `set`,
-- `has`, ...) with their natural Lua semantics; class getters / setters receive
-- the receiver, like JS accessors.
local class = require("cordis.class")
local Map = require("cordis.ordered").Map
-- P6: every write to an existing object bumps the resolution epoch (cordis/resolve_epoch.lua)
local epoch = require("cordis.resolve_epoch")

local M = {}

local state = setmetatable({}, { __mode = "k" })
M._state = state

local OBJ = { __name = "cordis.Object" }
M.OBJ = OBJ

-- special key: a function stored under it formats `tostring(obj)`
M.inspect = require("cordis.symbols").symbolFor("cordis.inspect")

local function isObject(x)
  return state[x] ~= nil
end
M.is = isObject

-- let `Class.is(x)` see through proxies and derived objects
class.unwrap = function(x)
  local s = state[x]
  while s do
    if s.kind == "proxy" then
      x = s.target
    else
      x = s.proto
    end
    s = state[x]
  end
  return x
end

local get, set, has, defineOwn

function get(o, k, receiver)
  local s = state[o]
  -- P5: the plain prototype chain is walked in a loop (the same lookups in the same order as
  -- the recursive form: own, then the prototype's), without a call per level
  while s and s.kind == "plain" do
    local node = s.own._index[k]
    if node then
      return node.v
    end
    o = s.proto
    if o == nil then
      return nil
    end
    s = state[o]
  end
  if s then
    do -- proxy
      local trap = s.handler.get
      if trap then
        return trap(s.target, k, receiver)
      end
      return get(s.target, k, receiver)
    end
  end
  local t = type(o)
  if t == "table" then
    local cls = class.classOf(o)
    if cls then
      local v = rawget(o, k)
      if v ~= nil then
        return v
      end
      return class.lookup(cls, k, receiver)
    end
    return o[k]
  elseif t == "function" then
    return nil
  elseif t == "string" then
    return string[k]
  end
  return nil
end

function defineOwn(o, k, v)
  epoch.n = epoch.n + 1
  local s = state[o]
  if s then
    if s.kind == "plain" then
      if v == nil then
        s.own:delete(k)
      else
        s.own:set(k, v)
      end
      return true
    end
    local trap = s.handler.defineProperty
    if trap then
      return trap(s.target, k, v)
    end
    return defineOwn(s.target, k, v)
  end
  if type(o) == "table" then
    rawset(o, k, v)
    return true
  end
  return false
end

function set(o, k, v, receiver)
  epoch.n = epoch.n + 1
  local s = state[o]
  if s then
    if s.kind == "plain" then
      if s.own:has(k) or s.proto == nil then
        if receiver == o then
          if v == nil then
            s.own:delete(k)
          else
            s.own:set(k, v)
          end
          return true
        end
        return defineOwn(receiver, k, v)
      end
      return set(s.proto, k, v, receiver)
    else
      local trap = s.handler.set
      if trap then
        return trap(s.target, k, v, receiver)
      end
      return set(s.target, k, v, receiver)
    end
  end
  if type(o) == "table" then
    local cls = class.classOf(o)
    if cls and rawget(o, k) == nil then
      local setter = class.findSetter(cls, k)
      if setter then
        setter(receiver, v)
        return true
      elseif setter == false then
        return false
      end
    end
    if receiver == o then
      if cls then
        rawset(o, k, v)
      else
        o[k] = v
      end
      return true
    end
    return defineOwn(receiver, k, v)
  end
  return false
end

function has(o, k)
  local s = state[o]
  if s then
    if s.kind == "plain" then
      if s.own:has(k) then
        return true
      end
      if s.proto ~= nil then
        return has(s.proto, k)
      end
      return false
    end
    local trap = s.handler.has
    if trap then
      return trap(s.target, k)
    end
    return has(s.target, k)
  end
  if type(o) == "table" then
    local cls = class.classOf(o)
    if cls then
      return rawget(o, k) ~= nil or class.defines(cls, k)
    end
    return o[k] ~= nil
  end
  return false
end

M.get, M.set, M.has, M.defineOwn = get, set, has, defineOwn

local function hasOwn(o, k)
  local s = state[o]
  if s then
    if s.kind == "plain" then
      return s.own:has(k)
    end
    return hasOwn(s.target, k)
  end
  if type(o) == "table" then
    return rawget(o, k) ~= nil
  end
  return false
end
M.hasOwn = hasOwn

-- own value without walking the prototype chain
function M.getOwn(o, k)
  local s = state[o]
  if s then
    if s.kind == "plain" then
      return s.own:get(k)
    end
    return M.getOwn(s.target, k)
  end
  if type(o) == "table" then
    return rawget(o, k)
  end
end

function M.delete(o, k)
  epoch.n = epoch.n + 1
  local s = state[o]
  if s then
    if s.kind == "plain" then
      return s.own:delete(k)
    end
    local trap = s.handler.deleteProperty
    if trap then
      return trap(s.target, k)
    end
    return M.delete(s.target, k)
  end
  if type(o) == "table" then
    rawset(o, k, nil)
    return true
  end
  return false
end

function M.getPrototypeOf(o)
  local s = state[o]
  if s then
    if s.kind == "plain" then
      return s.proto
    end
    return M.getPrototypeOf(s.target)
  end
  if type(o) == "table" then
    local cls = class.classOf(o)
    return cls
  end
end

function M.setPrototypeOf(o, p)
  epoch.n = epoch.n + 1
  local s = state[o]
  assert(s and s.kind == "plain", "setPrototypeOf: not a plain object")
  s.proto = p
  return o
end

function M.ownKeys(o)
  local s = state[o]
  if s then
    if s.kind == "plain" then
      return s.own:keys()
    end
    return M.ownKeys(s.target)
  end
  local keys = {}
  if type(o) == "table" then
    for k in next, o do
      keys[#keys + 1] = k
    end
  end
  return keys
end

-- `for..in` order: own keys, then up the prototype chain, deduplicated
function M.keys(o)
  local result, seen = {}, {}
  local cur = o
  while cur ~= nil and isObject(cur) do
    for _, k in ipairs(M.ownKeys(cur)) do
      if not seen[k] then
        seen[k] = true
        result[#result + 1] = k
      end
    end
    cur = M.getPrototypeOf(cur)
  end
  return result
end

-- own entries as a Lua array of { key, value }
function M.entries(o)
  local r = {}
  for _, k in ipairs(M.ownKeys(o)) do
    r[#r + 1] = { k, M.getOwn(o, k) }
  end
  return r
end

-- `Object.create(proto)` + `Object.assign(own)`; `own` may be a Lua table
-- (keys in `pairs` order; pass a list of {k, v} via `entries` for order)
function M.create(proto, own)
  local o = setmetatable({}, OBJ)
  state[o] = { kind = "plain", own = Map.new(), proto = proto }
  if own then
    if isObject(own) then
      for _, k in ipairs(M.ownKeys(own)) do
        state[o].own:set(k, M.getOwn(own, k))
      end
    else
      for k, v in pairs(own) do
        state[o].own:set(k, v)
      end
    end
  end
  return o
end

-- `Object.assign(target, ...sources)` (own keys of objects, pairs of tables)
function M.assign(target, ...)
  for i = 1, select("#", ...) do
    local src = select(i, ...)
    if src ~= nil then
      if isObject(src) then
        for _, k in ipairs(M.ownKeys(src)) do
          set(target, k, M.getOwn(src, k), target)
        end
      else
        for k, v in pairs(src) do
          set(target, k, v, target)
        end
      end
    end
  end
  return target
end

-- `new Proxy(target, handler)`; handler traps: get(target, k, receiver),
-- set(target, k, v, receiver), has(target, k), apply(target, thisArg, ...),
-- defineProperty(target, k, v), deleteProperty(target, k)
function M.proxy(target, handler)
  local o = setmetatable({}, OBJ)
  state[o] = { kind = "proxy", target = target, handler = handler }
  return o
end

function M.isProxy(o)
  local s = state[o]
  return s ~= nil and s.kind == "proxy"
end

function M.proxyTarget(o)
  local s = state[o]
  return s and s.target
end

-- is `x` callable (function, or a table with `__call`)?
local function callable(x)
  if type(x) == "function" then
    return true
  end
  local s = state[x]
  if s then
    if s.kind == "proxy" then
      return s.handler.apply ~= nil or callable(s.target)
    end
    local p = s.proto
    while p ~= nil and state[p] and state[p].kind == "plain" do
      p = state[p].proto
    end
    return p ~= nil and callable(p)
  end
  local mt = getmetatable(x)
  return type(mt) == "table" and rawget(mt, "__call") ~= nil
end
M.callable = callable

-- `Reflect.apply(fn, thisArg, args)`; `self` is the object being called
-- (relevant for objects whose prototype is a callable class instance)
local function apply(fn, self, ...)
  local s = state[fn]
  if s then
    if s.kind == "proxy" then
      local trap = s.handler.apply
      if trap then
        return trap(s.target, nil, ...)
      end
      return apply(s.target, self, ...)
    end
    -- a plain object inherits callability from its prototype chain
    local p = s.proto
    while p ~= nil and state[p] and state[p].kind == "plain" do
      p = state[p].proto
    end
    if p == nil then
      error("attempt to call a non-callable object", 2)
    end
    return apply(p, self, ...)
  end
  if type(fn) == "function" then
    return fn(...)
  end
  local mt = getmetatable(fn)
  local call = type(mt) == "table" and rawget(mt, "__call")
  if call then
    return call(self, ...)
  end
  error("attempt to call a " .. type(fn) .. " value", 2)
end
M.apply = apply

OBJ.__index = function(o, k)
  -- P7: a proxy's get trap is called here, as `get` would as its first step
  local s = state[o]
  if s.kind == "proxy" then
    local trap = s.handler.get
    if trap then
      return trap(s.target, k, o)
    end
  end
  return get(o, k, o)
end
OBJ.__newindex = function(o, k, v)
  set(o, k, v, o)
end
OBJ.__call = function(o, ...)
  return apply(o, o, ...)
end
OBJ.__tostring = function(o)
  local f = get(o, M.inspect, o)
  if f then
    return f(o)
  end
  local s = state[o]
  if s and s.kind == "proxy" then
    return tostring(s.target)
  end
  return "Object"
end

return M
