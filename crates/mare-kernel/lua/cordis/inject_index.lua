-- Performance deviation P2: which fibers inject a service name.
--
-- ReflectService:notify(names) walks every fiber of every runtime and checks
-- `has(fiber.inject, name)`; upstream does the same. This index lets it skip the
-- walk when no fiber injects any of the names, and skip each fiber that injects
-- none of them, so what `notify` does to the fibers (and in which order) is
-- unchanged. A fiber's `inject` is set in its constructor and by `_replace` only,
-- always a fresh table from `Inject.resolve`, and never changed afterwards.
local proto = require("cordis.proto")

local M = {}

local weak = { __mode = "k" }
-- name -> set of fibers whose inject has it
local byName = {}
-- fibers whose inject can't be indexed (not a proto object or a plain table):
-- always candidates
local always = setmetatable({}, weak)
-- fiber -> the names it is indexed under
local indexed = setmetatable({}, weak)

local function namesOf(inject)
  local out, seen = {}, {}
  local o = inject
  while o ~= nil do
    if proto.is(o) then
      for _, k in ipairs(proto.ownKeys(o)) do
        if not seen[k] then
          seen[k] = true
          out[#out + 1] = k
        end
      end
      o = proto.getPrototypeOf(o)
    elseif type(o) == "table" and getmetatable(o) == nil then
      for k in pairs(o) do
        if not seen[k] then
          seen[k] = true
          out[#out + 1] = k
        end
      end
      o = nil
    else
      return nil
    end
  end
  return out
end

function M.remove(fiber)
  always[fiber] = nil
  local names = indexed[fiber]
  if not names then
    return
  end
  indexed[fiber] = nil
  for _, name in ipairs(names) do
    local set = byName[name]
    if set then
      set[fiber] = nil
      if next(set) == nil then
        byName[name] = nil
      end
    end
  end
end

function M.set(fiber, inject)
  M.remove(fiber)
  if inject == nil then
    return
  end
  local names = namesOf(inject)
  if not names then
    always[fiber] = true
    return
  end
  indexed[fiber] = names
  for _, name in ipairs(names) do
    local set = byName[name]
    if not set then
      set = setmetatable({}, weak)
      byName[name] = set
    end
    set[fiber] = true
  end
end

-- whether some fiber may inject one of `names`
function M.any(names)
  if next(always) ~= nil then
    return true
  end
  for _, name in ipairs(names) do
    local set = byName[name]
    if set and next(set) ~= nil then
      return true
    end
  end
  return false
end

-- whether `fiber` may inject one of `names`
function M.injects(fiber, names)
  if always[fiber] then
    return true
  end
  for _, name in ipairs(names) do
    local set = byName[name]
    if set and set[fiber] then
      return true
    end
  end
  return false
end

return M
