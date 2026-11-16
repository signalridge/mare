-- Ported from cordis packages/core/src/utils.ts (DisposableList, `:8-50`) (MIT, (c) Shigma)
local Map = require("cordis.ordered").Map

---An ordered list whose entries are removed through the disposers returned on insertion.
---@class cordis.DisposableList
local DisposableList = {}
DisposableList.__index = DisposableList
DisposableList.__name = "cordis.DisposableList"

function DisposableList.new()
  return setmetatable({
    sn = 0,
    head = Map.new(),
    tail = Map.new(),
    weak = setmetatable({}, { __mode = "k" }),
  }, DisposableList)
end

function DisposableList.is(x)
  return getmetatable(x) == DisposableList
end

function DisposableList:length()
  return self.head:size() + self.tail:size()
end

function DisposableList:push(value)
  self.sn = self.sn + 1
  local sn = self.sn
  self.tail:set(sn, value)
  self.weak[value] = sn
  return function()
    return self.tail:delete(sn)
  end
end

function DisposableList:unshift(value)
  self.sn = self.sn + 1
  local sn = -self.sn
  self.head:set(sn, value)
  self.weak[value] = sn
  return function()
    return self.head:delete(sn)
  end
end

function DisposableList:delete(value)
  local sn = self.weak[value]
  if not sn then
    return false
  end
  return (sn < 0 and self.head or self.tail):delete(sn)
end

function DisposableList:clear()
  local values = self:values()
  self.head:clear()
  self.tail:clear()
  return values
end

---Entries in order: unshifted ones (most recent first), then pushed ones.
function DisposableList:values()
  local r = {}
  local heads = self.head:values()
  for i = #heads, 1, -1 do
    r[#r + 1] = heads[i]
  end
  for _, v in self.tail:pairs() do
    r[#r + 1] = v
  end
  return r
end

function DisposableList:pairs()
  local values = self:values()
  local i = 0
  return function()
    i = i + 1
    return values[i]
  end
end

DisposableList.__len = DisposableList.length

return DisposableList
