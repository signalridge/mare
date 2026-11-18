-- Minimal class convention (deviation D4): JS `class` / `new` / `instanceof`.
--
--   local Foo = class("Foo", Parent)
--   function Foo:constructor(...) end
--   Foo.__get.prop = function(self) end   -- getter (receives the receiver)
--   Foo.__set.prop = function(self, v) end
--   local foo = Foo.new(...)
--
-- An instance is a plain Lua table whose metatable is its class. Lookups that
-- miss the instance walk the class chain: getters first, then plain members.
local M = {}

local METAMETHODS = {
  "__call",
  "__tostring",
  "__eq",
  "__lt",
  "__le",
  "__len",
  "__concat",
  "__unm",
  "__add",
  "__close",
}

local function isClass(x)
  return type(x) == "table" and rawget(x, "__class") == true
end
M.isClass = isClass

-- look up `k` along the class chain of `cls`, calling getters with `receiver`
local function lookup(cls, k, receiver)
  local c = cls
  while c do
    local getters = rawget(c, "__get")
    local g = getters and rawget(getters, k)
    if g then
      return g(receiver)
    end
    local v = rawget(c, k)
    if v ~= nil then
      return v
    end
    c = rawget(c, "super")
  end
end
M.lookup = lookup

-- does the class chain define `k` (member, getter or setter)?
local function defines(cls, k)
  local c = cls
  while c do
    if rawget(c, k) ~= nil then
      return true
    end
    local getters = rawget(c, "__get")
    if getters and rawget(getters, k) then
      return true
    end
    local setters = rawget(c, "__set")
    if setters and rawget(setters, k) then
      return true
    end
    c = rawget(c, "super")
  end
  return false
end
M.defines = defines

local function findSetter(cls, k)
  local c = cls
  while c do
    local setters = rawget(c, "__set")
    local s = setters and rawget(setters, k)
    if s then
      return s
    end
    local getters = rawget(c, "__get")
    -- a getter without setter makes the property read-only
    if getters and rawget(getters, k) then
      return false
    end
    c = rawget(c, "super")
  end
end
M.findSetter = findSetter

local function classOf(x)
  if type(x) ~= "table" then
    return nil
  end
  local mt = getmetatable(x)
  if isClass(mt) then
    return mt
  end
end
M.classOf = classOf

local function new(cls, ...)
  local self = setmetatable({}, cls)
  local ctor = lookup(cls, "constructor", self)
  if ctor then
    local result = ctor(self, ...)
    if result ~= nil then
      return result
    end
  end
  return self
end

---Construct an instance of `cls` (upstream `new Class(...)`). The library constructs components
---through this, never through `cls.new`: `new` is an ordinary field, so a class may define a
---method named `new` (a service contract may require one), which then shadows the convenience
---`Class.new` but not construction (deviation D4).
M.construct = new

local function is(cls, x)
  if M.unwrap and type(x) == "table" and not isClass(getmetatable(x)) then
    x = M.unwrap(x)
  end
  local c = classOf(x)
  while c do
    if c == cls then
      return true
    end
    c = rawget(c, "super")
  end
  return false
end

function M.class(name, parent)
  local cls = {
    __class = true,
    __name = name,
    name = name,
    super = parent,
    __get = {},
    __set = {},
  }
  cls.__index = function(self, k)
    return lookup(cls, k, self)
  end
  cls.__newindex = function(self, k, v)
    local s = findSetter(cls, k)
    if s then
      return s(self, v)
    end
    if s == false then
      error(string.format("cannot set read-only property %q", tostring(k)), 2)
    end
    rawset(self, k, v)
  end
  if parent then
    for _, mm in ipairs(METAMETHODS) do
      local f = rawget(parent, mm)
      if f ~= nil then
        cls[mm] = f
      end
    end
  end
  cls.new = function(...)
    return new(cls, ...)
  end
  cls.is = function(x)
    return is(cls, x)
  end
  -- statics and methods are inherited; metamethods of the class table itself
  -- are not those of its instances
  return setmetatable(cls, {
    __index = parent,
    __tostring = function()
      return "class " .. name
    end,
  })
end

return M
