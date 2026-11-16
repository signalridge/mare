-- Ported from cordis packages/core/src/events.ts (MIT, (c) Shigma)
local proto = require("cordis.proto")
local class = require("cordis.class").class
local symbols = require("cordis.symbols")
local S = symbols.symbols
local errors = require("cordis.error")
local future = require("cordis.future")
local Future = future.Future
local DisposableList = require("cordis.list")

local M = {}

-- (deviation D7) `null` is `nil` or `cordis.null`
local function isBailed(value)
  return value ~= nil and value ~= false and value ~= symbols.null
end
M.isBailed = isBailed

local EventsService = class("EventsService")
M.EventsService = EventsService

function EventsService:constructor(ctx)
  self.ctx = ctx
  self._hooks = {}
  rawset(self, S.tracker, { property = "ctx", noShadow = true })

  self:on("internal/listener", function(this, name, listener, options)
    if name == "internal/update" and not options.global then
      local fiber = this.fiber
      local hooks = fiber._hooks["internal/update"]
      if not hooks then
        hooks = DisposableList.new()
        fiber._hooks["internal/update"] = hooks
      end
      local method = options.prepend and "unshift" or "push"
      return fiber:effect(function()
        local removed = false
        local dispose = hooks[method](hooks, function(thisFiber, config, nextFn)
          if removed then
            return nextFn()
          end
          return listener(thisFiber, config, nextFn)
        end)
        return future.internal(function()
          removed = true
          return dispose()
        end)
      end, 'ctx.on("internal/update")')
    end
  end)

  self:on("internal/update", function(fiber, config, nextFn)
    local cbs = fiber._hooks["internal/update"] and fiber._hooks["internal/update"]:values() or {}
    local i = 0
    local function _next()
      i = i + 1
      local cb = cbs[i] or nextFn
      return cb(fiber, config, _next)
    end
    return _next()
  end, { global = true, prepend = true })

  self:on("internal/config", function(fiber, nextFn)
    return require("cordis.config").resolveConfig(fiber.runtime, nextFn())
  end)
end

local function isThisArg(x)
  local t = type(x)
  if t == "function" then
    return true
  end
  return t == "table" and not symbols.isSymbol(x) and x ~= symbols.null
end

-- returns thisArg, hooks, name, args (packed, without thisArg and name)
function EventsService:_resolve(mode, ...)
  local args = table.pack(...)
  local first = 1
  local thisArg
  if isThisArg(args[1]) then
    thisArg = args[1]
    first = 2
  end
  local name = args[first]
  local rest = table.pack(table.unpack(args, first + 1, args.n))
  if (type(name) ~= "string" or name:sub(1, 9) ~= "internal/") and self._hooks["internal/dispatch"] then
    local list = {}
    for i = 1, rest.n do
      list[i] = rest[i]
    end
    list.n = rest.n
    self:emit("internal/dispatch", mode, name, list, thisArg)
  end
  local filter = thisArg ~= nil and proto.get(thisArg, S.filter, thisArg) or nil
  local hooks = {}
  for _, hook in ipairs(self._hooks[name] or {}) do
    if hook.global or not filter or filter(thisArg, hook.ctx) then
      hooks[#hooks + 1] = hook
    end
  end
  return thisArg, hooks, name, rest
end

local function invoke(host, hook, thisArg, args, ...)
  local all = {}
  local n = 0
  if thisArg ~= nil then
    n = 1
    all[1] = thisArg
  end
  for i = 1, args.n do
    all[n + i] = args[i]
  end
  n = n + args.n
  local extra = select("#", ...)
  for i = 1, extra do
    all[n + i] = (select(i, ...))
  end
  n = n + extra
  -- extension X1: a listener runs in the context it was registered in, called
  -- synchronously as upstream (`scope.run`) so dispatch results are unchanged
  return future.runSync(host, hook.scope, hook.callback, table.unpack(all, 1, n))
end

---@deprecated
function EventsService:dispatch(mode, args)
  local thisArg, hooks = self:_resolve(mode, table.unpack(args, 1, args.n or #args))
  local host = self.ctx.host
  local result = {}
  for i, hook in ipairs(hooks) do
    result[i] = function(...)
      if hook.removed then
        if mode == "waterfall" then
          local n = select("#", ...)
          local last = select(n, ...)
          return last()
        end
        return nil
      end
      -- upstream (events.ts:96-106) passes only the closure's own arguments (fidelity B1-3)
      return invoke(host, hook, thisArg, table.pack(...))
    end
  end
  return result
end

local function label(name)
  if symbols.isSymbol(name) then
    return tostring(name)
  end
  return string.format('"%s"', tostring(name))
end

local function parallel(self, ...)
  local thisArg, hooks, name, args = self:_resolve("parallel", ...)
  local host = self.ctx.host
  local tasks = {}
  for i, hook in ipairs(hooks) do
    if hook.removed then
      tasks[i] = nil
    elseif hook.scope then
      -- extension X1: each listener starts as its own task in its registrant's
      -- context, so one that blocks natively does not delay the others
      local ok, result = pcall(future.start, host, hook.scope, function()
        -- tasks start in order: one removed by an earlier listener is skipped
        if hook.removed then
          return nil
        end
        return invoke(host, hook, thisArg, args)
      end)
      if ok then
        tasks[i] = Future.resolve(host, result)
      else
        tasks[i] = Future.reject(host, result)
      end
    else
      local ok, result = pcall(invoke, host, hook, thisArg, args)
      if ok then
        tasks[i] = Future.resolve(host, result)
      else
        tasks[i] = Future.reject(host, result)
      end
    end
  end
  local list = {}
  for i = 1, #hooks do
    list[i] = tasks[i] or Future.resolve(host, nil)
  end
  return Future.allSettled(host, list):_next(function(results)
    -- count rejections by status: a rejection may carry no reason (nil),
    -- which is kept as `cordis.null` (events.ts:113)
    local errs = { n = 0 }
    for _, r in ipairs(results) do
      if r.status == "rejected" then
        errs.n = errs.n + 1
        local reason = r.reason
        if reason == nil then
          reason = symbols.null
        end
        errs[errs.n] = reason
      end
    end
    if errs.n == 0 then
      return nil
    end
    error(errors.AggregateError.new(errs, "one or more listeners of event " .. label(name) .. " failed"), 0)
  end)
end

function EventsService:emit(...)
  local thisArg, hooks, _, args = self:_resolve("emit", ...)
  local host = self.ctx.host
  for _, hook in ipairs(hooks) do
    if not hook.removed then
      invoke(host, hook, thisArg, args)
    end
  end
end

-- emit on a teardown path: every listener runs even if another one fails
-- (fix-type deviation F4); errors are reported through `onError`
function EventsService:_emitIsolated(onError, ...)
  local thisArg, hooks, _, args = self:_resolve("emit", ...)
  local host = self.ctx.host
  for _, hook in ipairs(hooks) do
    if not hook.removed then
      local ok, err = pcall(invoke, host, hook, thisArg, args)
      if not ok then
        onError(err)
      end
    end
  end
end

local function serial(self, ...)
  local thisArg, hooks, _, args = self:_resolve("serial", ...)
  local host = self.ctx.host
  local f, resolve, reject = Future.withResolvers(host)
  local i = 0
  local function step()
    while true do
      i = i + 1
      local hook = hooks[i]
      if not hook then
        return resolve(nil)
      end
      if not hook.removed then
        local ok, result = pcall(invoke, host, hook, thisArg, args)
        if not ok then
          return reject(result)
        end
        -- `await` every result, as upstream: the next listener runs in a later
        -- job even after a synchronous result (events.ts:126-133)
        Future.resolve(host, result):_next(function(value)
          if isBailed(value) then
            return resolve(value)
          end
          step()
        end, reject)
        return
      end
    end
  end
  step()
  return f
end

function EventsService:bail(...)
  local thisArg, hooks, _, args = self:_resolve("bail", ...)
  local host = self.ctx.host
  for _, hook in ipairs(hooks) do
    if not hook.removed then
      local result = invoke(host, hook, thisArg, args)
      if isBailed(result) then
        return result
      end
    end
  end
end

function EventsService:waterfall(...)
  local thisArg, hooks, _, args = self:_resolve("waterfall", ...)
  local host = self.ctx.host
  local inner = args[args.n]
  args = table.pack(table.unpack(args, 1, args.n - 1))
  -- extension X1: the terminal `inner` belongs to the caller of `waterfall`; it
  -- runs in the caller's context, not in the last listener's
  local callerScope = future.capture(host)
  local index = 0
  local dispatch
  dispatch = function()
    index = index + 1
    while hooks[index] and hooks[index].removed do
      index = index + 1
    end
    local hook = hooks[index]
    if not hook then
      return future.runSync(host, callerScope, inner)
    end
    local called = false
    local function nextFn()
      if called then
        error(errors.Error.new("next() called multiple times"), 2)
      end
      called = true
      return dispatch()
    end
    return invoke(host, hook, thisArg, args, nextFn)
  end
  return dispatch()
end

-- `parallel` / `serial` are async upstream (events.ts:108, :126): an error while
-- resolving the dispatch rejects the returned Future (fidelity B1-2)
function EventsService:parallel(...)
  local ok, result = pcall(parallel, self, ...)
  if ok then
    return result
  end
  return Future.reject(self.ctx.host, result)
end

function EventsService:serial(...)
  local ok, result = pcall(serial, self, ...)
  if ok then
    return result
  end
  return Future.reject(self.ctx.host, result)
end

function EventsService:register(lbl, name, callback, options)
  local this = self
  local method = options.prepend and "unshift" or "push"
  return self.ctx.fiber:effect(function()
    local hooks = this._hooks[name]
    if not hooks then
      hooks = {}
      this._hooks[name] = hooks
    end
    local hook = {
      ctx = this.ctx,
      callback = callback,
      prepend = options.prepend,
      global = options.global,
      scope = future.capture(this.ctx.host),
    }
    if method == "unshift" then
      table.insert(hooks, 1, hook)
    else
      hooks[#hooks + 1] = hook
    end
    return future.internal(function()
      return this:unregister(name, hook)
    end)
  end, lbl)
end

function EventsService:unregister(name, hook)
  hook.removed = true
  local hooks = self._hooks[name]
  if not hooks then
    return
  end
  for i, h in ipairs(hooks) do
    if h == hook then
      table.remove(hooks, i)
      if #hooks == 0 then
        self._hooks[name] = nil
      end
      return true
    end
  end
end

function EventsService:on(name, listener, options)
  if type(options) ~= "table" then
    options = { prepend = options }
  end

  -- handle special events
  self.ctx.fiber:assertActive()
  listener = self.ctx.reflect:bind(listener)
  -- extension X1: a listener handed to `internal/listener` (e.g. the per-fiber
  -- `internal/update` hooks) still runs in its registrant's context
  local host = self.ctx.host
  local scope = future.capture(host)
  local special = listener
  if scope then
    local bound = listener
    special = function(...)
      return future.runSync(host, scope, bound, ...)
    end
  end
  local result = self:bail(self.ctx, "internal/listener", name, special, options)
  if result then
    return result
  end

  local lbl
  if type(name) == "string" then
    lbl = string.format("ctx.on(%q)", name)
  else
    lbl = "ctx.on(" .. tostring(name) .. ")"
  end
  return self:register(lbl, name, listener, options)
end

function EventsService:once(name, listener, options)
  local host = self.ctx.host
  local scope = future.capture(host)
  local dispose
  dispose = self:on(name, function(...)
    dispose()
    return future.runSync(host, scope, listener, ...)
  end, options)
  return dispose
end

return M
