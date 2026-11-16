-- Ported from cordis packages/loader/src/config/entry.ts (MIT, (c) Shigma)
--
-- Deviations (docs/deviations.md, loader section): LD-1 Lua expressions;
-- LD-6 `cordis.null` deletes an option; LD-8 no key sorting; LD-9 the part of
-- each upstream `async` method before its first `await` runs in the caller,
-- the rest in a host task or a Future chain; LD-11 getters through `__get`.
local cordis = require("cordis")
local utils = require("cordis.loader.utils")
local isolate = require("cordis.loader.isolate")
local treeModule = require("cordis.loader.tree")
local proto = cordis.proto
local Future = cordis.Future

local M = {}

local copy = utils.copy

-- JS `!!value` with Lua truthiness (LD-1)
local function truthy(v)
  return v ~= nil and v ~= false and v ~= cordis.null
end

local Entry = cordis.class("Entry")
M.Entry = Entry

Entry.key = cordis.symbolFor("cordis.entry")

-- holds the entry's `inject` and creates the inner fiber as its child
local outer = { name = "loader:outer" }
function outer.apply(ctx)
  return cordis.asyncIter(function(yield)
    local entry = ctx[Entry.key]
    -- re-imported so that a module reloaded by HMR in between is used
    local exports = entry:_import():await()
    -- stops here if a dependency was lost during the import
    yield(function() end)
    if exports then
      entry:_start(ctx, exports.component)
    end
  end)()
end
M.outer = outer

function Entry.isOuter(fiber)
  return fiber.runtime ~= nil and fiber.runtime.callback == outer.apply
end

function Entry:constructor(loader)
  local Context = cordis.Context
  self.loader = loader
  self.ctx = loader.ctx:extend({ [Entry.key] = self })
  self.ctx[Context.isolate] = proto.create(self.ctx[Context.isolate])
  -- safety: call `entry:update()` immediately after creating an entry
  self.options = {}
  self.inject = proto.create(nil)
  self._disposing = false
  self._intercept = proto.create(nil)

  self.getOuterStack = function()
    return self.parent:getOuterStack(self.options.id)
  end

  self.trace = function(path)
    local parts = {}
    for i, key in ipairs(path) do
      parts[i] = tostring(key)
    end
    return {
      label = table.concat(parts, "."),
      locate = function(expr, offset)
        return self:locateExpr(path, expr, offset)
      end,
      getOuterStack = self.getOuterStack,
    }
  end
end

function Entry.merge(target, options)
  for _, key in ipairs(utils.ownKeys(options)) do
    local value = utils.getOwn(options, key)
    if value == cordis.null then
      if proto.is(target) then
        proto.delete(target, key)
      else
        target[key] = nil
      end
    else
      target[key] = value
    end
  end
  return target
end

Entry.__get.context = function(self)
  return self.ctx
end

Entry.__get.id = function(self)
  local id = self.options.id
  local entry = self.parent.tree.ctx.fiber.entry
  if entry then
    id = entry.id .. treeModule.EntryTree.sep .. id
  end
  return id
end

-- nil while the outer fiber is pending
function Entry:_evaluationContext()
  if not self.outerFiber then
    return self.ctx
  end
  if self.outerFiber.committed then
    return self.outerFiber.ctx
  end
end

function Entry:_resolveDisabled(ctx)
  local disabled = self.options.disabled
  local ok, result = pcall(function()
    if utils.isLuaExpr(disabled) then
      return truthy(utils.evaluate(ctx, disabled.__luaExpr, self.trace({ "disabled" })))
    end
    return truthy(disabled)
  end)
  if ok then
    self._verdict = result
  else
    self.ctx.logger:error(result)
    self._verdict = true
  end
end

Entry.__get.disabled = function(self)
  -- group is always enabled
  if self.options.group then
    return false
  end
  return self._verdict ~= false or self:_parentDisabled()
end

function Entry:_parentDisabled()
  local entry = self.parent.ctx.fiber.entry
  while entry do
    if entry._verdict ~= false then
      return true
    end
    entry = entry.parent.ctx.fiber.entry
  end
  return false
end

function Entry:_blocked()
  if self.options.group then
    return false
  end
  -- an expression waits for the patched context
  if not utils.isLuaExpr(self.options.disabled) and truthy(self.options.disabled) then
    self._verdict = true
    return true
  end
  return self:_parentDisabled()
end

function Entry:evaluate(expr)
  local ctx = self:_evaluationContext()
  if not ctx then
    error(cordis.Error.new("entry " .. self.id .. " is waiting for its dependencies"), 2)
  end
  return utils.evaluate(ctx, expr)
end

function Entry:_hasOuter()
  return #proto.ownKeys(self.inject) > 0
end

-- returns whether `inject` changed, or nil on failure
function Entry:_resolveInject()
  local ok, inject = pcall(function()
    local inject = cordis.Inject.resolve(self.options.inject)
    for _, key in ipairs(proto.ownKeys(inject)) do
      local value = utils.interpolate(self.parent.ctx, inject[key], self.trace, { "inject", key })
      -- an empty value keeps the dependency, without config (registry.ts:43);
      -- assigning nil would delete the key
      if value == nil then
        value = cordis.null
      end
      inject[key] = value
    end
    return inject
  end)
  if not ok then
    self.ctx.logger:error(inject)
    self.inject = proto.create(nil)
    self._verdict = true
    return nil
  end
  -- strict: `cordis.null` and a missing key differ
  local changed = not utils.deepEqual(inject, self.inject)
  self.inject = inject
  return changed
end

function Entry:_applyIntercept(ctx)
  local ok, err = pcall(function()
    utils.swap(self._intercept, utils.interpolate(ctx, self.options.intercept, self.trace, { "intercept" }))
  end)
  if ok then
    return true
  end
  self.ctx.logger:error(err)
  -- the component does not run with an intercept that cannot be evaluated
  self._verdict = true
  return false
end

-- `async _patchContext(diff)`
function Entry:_patchContext(diff)
  local Context = cordis.Context
  return utils.try(self.ctx.host, isolate.patchIsolate, self, function()
    proto.setPrototypeOf(self.ctx, self.parent.ctx)
    proto.setPrototypeOf(self._intercept, self.parent.ctx[Context.intercept])

    if self.outerFiber then
      if self.outerFiber.state ~= cordis.FiberState.ACTIVE then
        return
      end
      return self:_reconcile(self.outerFiber.ctx, diff)
    elseif self.innerFiber and self.innerFiber.uid then
      return self:_reconcile(self.ctx, diff)
    end
  end)
end

local function includes(list, value)
  for _, v in ipairs(list) do
    if v == value then
      return true
    end
  end
  return false
end

-- `async _reconcile(ctx, diff)`
function Entry:_reconcile(ctx, diff)
  return utils.try(self.ctx.host, function()
    if not (self.innerFiber and self.innerFiber.uid) then
      -- the reactivation evaluates `disabled`
      return self.outerFiber and self.outerFiber:restart()
    end
    self:_resolveDisabled(ctx)
    if self.disabled or not self:_applyIntercept(ctx) then
      self:_dispose(self.innerFiber)
      return
    end
    if includes(diff, "config") or self.options.group then
      return self.innerFiber:update(self.options.config, true)
    end
  end)
end

-- `async refresh()`
function Entry:refresh()
  return utils.try(self.ctx.host, function()
    if self.outerFiber or self.innerFiber then
      return
    end
    if self:_resolveInject() == nil then
      return
    end
    if self:_blocked() then
      return
    end
    return self:init()
  end)
end

-- `async update(options, create = false, force = false)`; the options are
-- assigned before this returns
function Entry:update(options, create, force)
  return utils.try(self.ctx.host, function()
    local legacy = copy(self.options)

    -- step 1: update options
    if create then
      self.options = options
    else
      Entry.merge(self.options, options)
    end

    -- step 2: resolve inject
    local changed = self:_resolveInject()
    if changed == nil then
      self:dispose()
      return
    end

    -- step 3: execute
    if self:_blocked() then
      self:dispose()
      return
    end

    -- the component and the outer fiber are bound when they are created
    local rebuild = changed or self.options.name ~= legacy.name
    local active = self.outerFiber or (self.innerFiber and self.innerFiber.uid)
    if rebuild or not active then
      -- the disposal is part of the init task, so a concurrent update joins it
      return self:init(active and self:dispose() or nil)
    end

    -- step 4: check if options are changed
    local keys, diff = {}, {}
    for _, key in ipairs(utils.ownKeys(self.options)) do
      keys[key] = true
    end
    for _, key in ipairs(utils.ownKeys(legacy)) do
      keys[key] = true
    end
    for key in pairs(keys) do
      if not utils.deepEqual(self.options[key], legacy[key]) then
        diff[#diff + 1] = key
      end
    end
    if #diff == 0 and not force then
      return
    end
    return self:_patchContext(diff)
  end)
end

function Entry:dispose()
  local fiber = self.outerFiber or self.innerFiber
  self.outerFiber = nil
  return self:_dispose(fiber)
end

function Entry:_dispose(fiber)
  self._disposing = true
  local ok, result = pcall(function()
    return fiber and fiber:dispose()
  end)
  self._disposing = false
  if not ok then
    error(result, 0)
  end
  return result
end

function Entry:getLocation(path)
  return self.parent.tree:getLocation(self.options.id, path or {})
end

function Entry:locateExpr(path, expr, offset)
  return self.parent.tree:locateExpr(self.options.id, path, expr, offset)
end

function Entry:traceValidation(err)
  local frames = self.getOuterStack()
  -- an entry outside any source has nothing to point to
  if #frames == 0 then
    return
  end
  local issues = {}
  for i, issue in ipairs(err.issues) do
    issues[i] = { message = issue.message, path = cordis.ValidationError.normalizePath(issue.path) }
  end
  local function locate(path)
    local full = { "config" }
    table.move(path, 1, #path, 2, full)
    return self:getLocation(full)
  end
  utils.relocate(err, utils.formatIssues("invalid config", issues, locate), frames)
end

function Entry:_reportImport(err)
  if treeModule.ModuleNotFoundError.is(err) then
    local location = self:getLocation({ "name" })
    if location then
      -- before the searcher hints
      local first, rest = err.message:match("^([^\n]*)(.*)$")
      utils.relocate(err, first .. " (at name, " .. utils.formatLocation(location) .. ")" .. rest, self.getOuterStack())
    end
  end
  self.ctx.logger:error(err)
end

-- LD-P1: per loader (keyed by its store, the same table whichever proxy reads
-- it), the entries whose init settled and whose fibers are still settling
local settling = setmetatable({}, { __mode = "k" })

-- `async init(disposeTask)`
function Entry:init(disposeTask)
  local host = self.ctx.host
  local task = self._initTask
  if not task then
    task = self:_init(disposeTask)
    self._initTask = task
  end
  local function release()
    -- `_init()` releases the task before creating fibers, whose apply may start another
    if self._initTask == task then
      self._initTask = nil
    end
  end
  return task:next(function()
    release()
    -- failures are already reported by the fiber; we only need it to settle
    -- LD-P1: upstream walks every entry (`loader.getTasks()`) after each one
    -- settles; here only the last of the entries settling at once walks them
    local loader = self.loader
    local key = loader.store
    settling[key] = (settling[key] or 0) + 1
    utils.spawn(host, function()
      pcall(function()
        cordis.tick(host)
        if self.outerFiber then
          self.outerFiber:await():await()
        end
        if self.innerFiber then
          self.innerFiber:await():await()
        end
      end)
      local left = settling[key] - 1
      settling[key] = left > 0 and left or nil
      if left > 0 or #loader:getTasks() > 0 then
        return
      end
      self.ctx.reflect:notify({ "loader" })
    end)
  end, function(err)
    release()
    error(err, 0)
  end)
end

-- `async _import()`: `{ component }`, or nil after reporting the failure
function Entry:_import()
  local host = self.ctx.host
  return utils
    .try(host, function()
      return self.parent.tree:import(self.options.name, self.getOuterStack)
    end)
    :next(function(exports)
      return { component = self.loader:unwrapExports(exports) }
    end, function(err)
      self:_reportImport(err)
    end)
end

-- `async _init(disposeTask)`: everything runs after the first `await`
function Entry:_init(disposeTask)
  local host = self.ctx.host
  return utils.spawn(host, function()
    -- `await disposeTask` yields even when there is nothing to wait for
    cordis.tick(host)
    cordis.await(disposeTask)
    -- a later update has already rebuilt the entry
    if self.outerFiber or (self.innerFiber and self.innerFiber.uid) then
      return
    end
    self._verdict = nil
    local name = self.options.name
    local exports = self:_import():await()
    -- the name may change while the module is imported
    if name ~= self.options.name then
      return self:_init():await()
    end
    if not exports or not self:_registered() or self:_blocked() then
      return
    end
    self:_patchContext({}):await()
    if name ~= self.options.name then
      return self:_init():await()
    end
    if not self:_registered() or self:_blocked() then
      return
    end
    self._initTask = nil
    if self:_hasOuter() then
      local component = { name = outer.name, apply = outer.apply, inject = self.inject }
      self.outerFiber = self.ctx.registry:use(component, nil, self.getOuterStack)
    else
      self:_start(self.ctx, exports.component)
    end
  end)
end

function Entry:_registered()
  return self.parent.tree.store[self.options.id] == self
end

function Entry:_start(ctx, component)
  local Context = cordis.Context
  if not self:_registered() then
    return
  end
  -- a group still starts; its verdict only reaches its children
  self:_resolveDisabled(ctx)
  if self.disabled or not self:_applyIntercept(ctx) then
    return
  end
  self.loader:showLog(self, "apply")
  local innerContext = ctx:extend({ [Context.intercept] = self._intercept })
  self.innerFiber = innerContext.registry:use(component, self.options.config, self.getOuterStack)
end

return M
