-- Ported from cordis packages/loader/src/config/isolate.ts (MIT, (c) Shigma)
--
-- Isolate maps are JS-like objects (`cordis.proto`); service symbols come
-- from `cordis.symbol` / `cordis.symbolFor`.
local cordis = require("cordis")
local future = require("cordis.future")
local utils = require("cordis.loader.utils")
local proto = cordis.proto
local ordered = cordis.ordered

local M = {}

local function noop() end

local function isPlainProtoChain(o)
  while o ~= nil do
    local s = proto._state[o]
    if not s or s.handler ~= nil then
      return false
    end
    o = s.proto
  end
  return true
end

local LocalRealm = cordis.class("LocalRealm")
M.LocalRealm = LocalRealm

function LocalRealm:constructor(entry)
  self.entry = entry
  self.store = {}
end

function LocalRealm:access(key)
  local symbol = self.store[key]
  if not symbol then
    symbol = cordis.symbol(key .. "#" .. self.entry.options.id)
    self.store[key] = symbol
  end
  return symbol
end

local function quote(value)
  if value:match("^[%w_]*$") then
    return value
  end
  return string.format("%q", value)
end

---The symbol of a service in a global realm, shared by every entry with the same label.
function M.accessGlobal(key, label)
  return cordis.symbolFor("cordis.isolate." .. quote(key) .. "@" .. quote(label))
end

---Whether `table` resolves `name` through `boundary`, that is, `boundary` is
---in the prototype chain of `table` and no table between them maps `name`.
local function within(table, boundary, name)
  while table ~= nil do
    if rawequal(table, boundary) then
      return true
    end
    if proto.hasOwn(table, name) then
      return false
    end
    table = proto.getPrototypeOf(table)
  end
  return false
end

-- `Object.entries(entry.options.isolate ?? {})`; a plain table has no key
-- order, so its names are sorted
local function isolateEntries(isolate)
  local result = {}
  if isolate == nil or rawequal(isolate, cordis.null) then
    return result
  end
  if proto.is(isolate) then
    for _, name in ipairs(proto.ownKeys(isolate)) do
      result[#result + 1] = { name, proto.getOwn(isolate, name) }
    end
    return result
  end
  for name, label in pairs(isolate) do
    result[#result + 1] = { name, label }
  end
  table.sort(result, function(a, b)
    return tostring(a[1]) < tostring(b[1])
  end)
  return result
end

local CLOSE_MT = {
  __close = function(guard)
    guard[1]()
  end,
}

local function snapshotIsolate(isolateOption)
  if isolateOption == nil then
    return nil, true
  end
  if rawequal(isolateOption, cordis.null) then
    return nil, false
  end
  return isolateEntries(isolateOption), false
end

local function applyPatch(entry, nextFn, entries, isNil, parentIsolate)
  local Context = cordis.Context
  local host = entry.ctx.host
  local oldMap = entry.ctx[Context.isolate]

  if isNil and not (entry._pendingNotify and #entry._pendingNotify > 0) then
    local s = proto._state[oldMap]
    if
      s
      and s.handler == nil
      and s.k1 == nil
      and (s.own == nil or s.own._size == 0)
      and rawequal(s.proto, parentIsolate)
      and isPlainProtoChain(parentIsolate)
    then
      return utils.try(host, nextFn):next(noop)
    end
  end

  -- step 1: generate new isolate map
  local newMap = proto.create(parentIsolate)
  if entries then
    for _, pair in ipairs(entries) do
      local name, label = pair[1], pair[2]
      if label == true then
        entry.realm = entry.realm or LocalRealm.new(entry)
        newMap[name] = entry.realm:access(name)
      else
        newMap[name] = M.accessGlobal(name, label)
      end
    end
  end

  -- step 2: generate service diff
  -- `inside`: whether the provider resolves the name through the entry
  local diff = ordered.Map.new()
  -- `for...in` includes the names inherited from the old and new parents
  local names = ordered.Set.new()
  for _, name in ipairs(proto.keys(oldMap)) do
    names:add(name)
  end
  for _, name in ipairs(proto.keys(newMap)) do
    names:add(name)
  end
  local store = entry.ctx.reflect.store
  for _, name in ipairs(names:values()) do
    local old, new = oldMap[name], newMap[name]
    if not rawequal(new, old) then
      for i = 1, 2 do
        local symbol = i == 1 and old or new
        local impl = symbol and store[symbol]
        if impl then
          if not impl.ctx.fiber then
            entry.ctx.logger:warn(cordis.Error.new("expected service " .. tostring(name) .. " to be implemented"))
          else
            -- the provision context, which may isolate the name apart from its fiber
            local inside = within(impl.ctx[Context.isolate], oldMap, name)
            diff:set(name, { old, new, inside })
            if not inside then
              break
            end
          end
        end
      end
    end
  end

  -- step 3: set prototype for transferred context
  proto.setPrototypeOf(entry.ctx[Context.isolate], parentIsolate)
  utils.swap(entry.ctx[Context.isolate], newMap)

  -- step 4: replace service impl synchronously before reconciliation so
  -- overlapping, re-entrant, or failing updates never observe a half-migrated store
  for _, symbols in ipairs(diff:values()) do
    local symbol1, symbol2, inside = symbols[1], symbols[2], symbols[3]
    local impl = symbol1 and store[symbol1]
    if inside and impl and symbol2 and not store[symbol2] then
      store[symbol2] = impl
      store[symbol1] = nil
      impl.isolate = symbol2
    end
  end

  -- step 5: reflect notify (both sides run even if one side throws)
  -- The fibers on each side of the transfer are notified from a context that
  -- resolves the names to that side, which reports the service of that side.
  -- The entry's isolate map is swapped in place, so `oldMap` is still the
  -- boundary; a context is affected if it lies on the other side of it.
  local notifyErrs
  local function notifySide(keysList, sideDiff, boundaryMap, side)
    local ok, err = pcall(function()
      local notifier = entry.ctx
      for _, name in ipairs(keysList) do
        local symbol = sideDiff:get(name)[side]
        if symbol then
          notifier = notifier:isolate(name, symbol)
        end
      end
      notifier.reflect:notify(keysList, function(ctx, name)
        local symbols = sideDiff:get(name)
        local symbol = symbols[side]
        return not not symbol
          and rawequal(ctx[Context.isolate][name], symbol)
          and within(ctx[Context.isolate], boundaryMap, name) ~= symbols[3]
      end)
    end)
    if not ok then
      notifyErrs = notifyErrs or {}
      if err == nil then
        err = cordis.null
      end
      notifyErrs[#notifyErrs + 1] = err
    end
  end

  local keys = diff:keys()
  local pendingList = entry._pendingNotify
  if #keys > 0 or (pendingList and #pendingList > 0) then
    local prevNotifying = entry._notifying
    entry._notifying = true
    local _ <close> = setmetatable({
      function()
        entry._notifying = prevNotifying
      end,
    }, CLOSE_MT)

    local activeNotify
    local _ <close> = setmetatable({
      function()
        if activeNotify and entry._activeNotify == activeNotify then
          entry._activeNotify = nil
          if activeNotify.nextSide <= 2 then
            local list = entry._pendingNotify
            if not list then
              list = {}
              entry._pendingNotify = list
            end
            list[#list + 1] = activeNotify
          end
        end
      end,
    }, CLOSE_MT)
    if #keys > 0 then
      activeNotify = { keys = keys, diff = diff, oldMap = oldMap, nextSide = 1 }
      entry._activeNotify = activeNotify
    end

    if pendingList and #pendingList > 0 then
      while entry._pendingNotify == pendingList and #pendingList > 0 do
        local pending = pendingList[1]
        for side = pending.nextSide, 2 do
          notifySide(pending.keys, pending.diff, pending.oldMap, side)
          pending.nextSide = side + 1
        end
        table.remove(pendingList, 1)
      end
      if entry._pendingNotify == pendingList then
        entry._pendingNotify = nil
      end
    end

    if activeNotify then
      for side = 1, 2 do
        notifySide(keys, diff, oldMap, side)
        activeNotify.nextSide = side + 1
      end
    end
  end

  -- step 6: reload / reconcile entry
  local task = utils.try(host, nextFn)
  if not notifyErrs then
    return task:next(noop)
  end
  return task:next(function()
    error(
      #notifyErrs == 1 and notifyErrs[1] or cordis.AggregateError.new(notifyErrs, "one or more observers failed"),
      0
    )
  end, function(nextErr)
    local allErrs = {}
    for _, err in ipairs(notifyErrs) do
      allErrs[#allErrs + 1] = err
    end
    if nextErr == nil then
      nextErr = cordis.null
    end
    allErrs[#allErrs + 1] = nextErr
    error(cordis.AggregateError.new(allErrs, "one or more errors occurred during isolate patch"), 0)
  end)
end

local function settleItem(entry, item, ok, res)
  if not item or item.settled then
    return
  end
  item.future._drainOnAwait = nil
  future.removeWaitDep(item.future, entry._patchingCo)
  item.settled = true
  if ok then
    item.resolve(res)
  else
    if res == nil then
      res = cordis.null
    end
    item.reject(res)
  end
end

local function drainQueue(entry)
  local queue = entry._patchQueue
  if not queue then
    return
  end
  while queue.head <= queue.tail do
    local idx = queue.head
    local item = queue[idx]
    queue[idx] = nil
    queue.head = idx + 1
    if item and not item.settled then
      local active = entry._activeItems
      active[#active + 1] = item
      local ok, res = pcall(applyPatch, entry, item.next, item.entries, item.isNil, item.parentIsolate)
      active[#active] = nil
      if not ok then
        entry._reconcileDirty = true
      end
      settleItem(entry, item, ok, res)
    end
  end
end

---Apply the isolation of an entry to its context, transfer service
---implementations in `store`, and notify affected fibers synchronously before
---running `next` to reconcile/reload the entry (returning a Future).
function M.patchIsolate(entry, nextFn)
  local Context = cordis.Context
  local host = entry.ctx.host
  local isolateOption = entry.options.isolate
  local parentIsolate = entry.parent.ctx[Context.isolate]
  local entries, isNil = snapshotIsolate(isolateOption)

  if entry._patching then
    local f, resolve, reject = cordis.Future.withResolvers(host)
    local queue = entry._patchQueue
    if not queue then
      queue = { head = 1, tail = 0 }
      entry._patchQueue = queue
    end
    local item = {
      next = nextFn,
      entries = entries,
      isNil = isNil,
      parentIsolate = parentIsolate,
      future = f,
      resolve = resolve,
      reject = reject,
      settled = false,
    }
    local cycleErr = cordis.Error.new("cannot await a re-entrant isolate update while notifying")
    future.addWaitDep(f, entry._patchingCo, cycleErr)
    f._drainOnAwait = function(waiterCo)
      if not entry._notifying and entry._patchingCo == (waiterCo or coroutine.running()) then
        f._drainOnAwait = nil
        drainQueue(entry)
        return true
      end
      return false
    end
    local tail = queue.tail + 1
    queue.tail = tail
    queue[tail] = item
    return f
  end

  entry._patching = true
  entry._patchingCo = coroutine.running()
  entry._patchQueue = nil
  entry._activeItems = {}
  local outerDone = false
  local _ <close> = setmetatable({
    function()
      local cancelErr
      local function getCancelErr()
        if not cancelErr then
          cancelErr = cordis.Error.new("isolate patch cancelled")
        end
        return cancelErr
      end
      local cancelled = false
      local active = entry._activeItems
      if active then
        for i = #active, 1, -1 do
          local item = active[i]
          active[i] = nil
          if item and not item.settled then
            cancelled = true
            pcall(settleItem, entry, item, false, getCancelErr())
          end
        end
      end
      local q = entry._patchQueue
      if q then
        while q.head <= q.tail do
          local idx = q.head
          local item = q[idx]
          q[idx] = nil
          q.head = idx + 1
          if item and not item.settled then
            cancelled = true
            pcall(settleItem, entry, item, false, getCancelErr())
          end
        end
      end
      if cancelled or not outerDone then
        entry._reconcileDirty = true
      end
      entry._patching = false
      entry._notifying = false
      entry._patchingCo = nil
      entry._patchQueue = nil
      entry._activeItems = nil
    end,
  }, CLOSE_MT)

  local ok, result = pcall(applyPatch, entry, nextFn, entries, isNil, parentIsolate)
  drainQueue(entry)
  if not ok then
    error(result, 0)
  end
  outerDone = true
  return result
end

return M
