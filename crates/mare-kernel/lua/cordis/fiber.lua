-- Ported from cordis packages/core/src/fiber.ts (MIT, (c) Shigma)
--
-- Async methods follow one rule: the synchronous prefix of the upstream
-- `async` function runs synchronously, the rest continues in host tasks or
-- Future reactions, and the method returns a Future.
local proto = require("cordis.proto")
local class = require("cordis.class").class
local construct = require("cordis.class").construct
local symbols = require("cordis.symbols")
local S = symbols.symbols
local errors = require("cordis.error")
local future = require("cordis.future")
local Future = future.Future
local trace = require("cordis.trace")
local Set = require("cordis.ordered").Set
local DisposableList = require("cordis.list")
local injectIndex = require("cordis.inject_index")
local resolveEpoch = require("cordis.resolve_epoch")

local M = {}

local FiberState = {
  PENDING = 0,
  LOADING = 1,
  ACTIVE = 2,
  FAILED = 3,
  DISPOSED = 4,
  UNLOADING = 5,
}
M.FiberState = FiberState
local PENDING, LOADING, ACTIVE, FAILED, DISPOSED, UNLOADING = 0, 1, 2, 3, 4, 5

local INACTIVE = "__INACTIVE__"

-- effect iterators  ---------------------------------------------

local Iter = { __name = "cordis.Iter" }
Iter.__index = Iter
local AsyncIter = { __name = "cordis.AsyncIter" }
AsyncIter.__index = AsyncIter

---`function*`: `cordis.iter(function(yield, ...) yield(dispose) end)`.
---Returns a function that, when called with `...`, produces the iterable.
function M.iter(fn)
  return function(...)
    return setmetatable({ fn = fn, args = table.pack(...) }, Iter)
  end
end

---`async function*`: runs in a host task; `yield(dispose)` hands over a
---disposer and stops the body once the effect is disposed.
function M.asyncIter(fn)
  return function(...)
    return setmetatable({ fn = fn, args = table.pack(...) }, AsyncIter)
  end
end

-- the private signal that unwinds an aborted async iterator body
local ABORT = setmetatable({}, {
  __name = "cordis.abort",
  __tostring = function()
    return "effect aborted"
  end,
})
M.ABORT = ABORT

local function invalidEffect()
  error(errors.TypeError.new("Invalid effect"), 0)
end

-- the Fiber class -----------------------------------------------------------------

local Fiber = class("Fiber")
M.Fiber = Fiber

-- Both public handles identify the same cleanup for framework-owned calls.
local cleanups = setmetatable({}, { __mode = "k" })

-- a user disposer runs in the execution context it was collected
-- in. Each registration gets its own entry (a library-internal closure over the
-- disposer and that scope), so one function collected from two contexts keeps
-- both. Library disposers (effect wrappers, internal closures) are kept as is.
local function remember(host, scope, d)
  if scope == nil or cleanups[d] or future.isInternal(d) then
    return d
  end
  return future.internal(function()
    return future.run(host, scope, d)
  end)
end

local function callDisposer(host, d)
  local cleanup = cleanups[d]
  if cleanup then
    return cleanup.join()
  end
  return future.call(host, d)
end

M._callDisposer = callDisposer

-- Run `list` in reverse order. Disposers start synchronously until one
-- returns a thenable; each later one starts after the previous one settled,
-- whether or not it failed. Returns `nil, err, failed` when all were
-- synchronous; otherwise a Future that settles after `settle(ok, err)` ran.
local function drainSerial(host, list, settle)
  local task
  local errCount, firstErr, errs = 0, nil, nil
  local function recordError(e)
    errCount = errCount + 1
    if errCount == 1 then
      firstErr = e
    else
      if not errs then
        errs = { firstErr == nil and symbols.null or firstErr }
      end
      errs[errCount] = e == nil and symbols.null or e
    end
  end
  for i = #list, 1, -1 do
    local d = list[i]
    if task then
      task = task:_next(function()
        return callDisposer(host, d)
      end, function(reason)
        recordError(reason)
        return callDisposer(host, d)
      end)
    else
      local ok, result = pcall(callDisposer, host, d)
      if not ok then
        recordError(result)
      elseif future.isThenable(result) then
        task = Future.resolve(host, result)
      end
    end
  end
  local function collectedError()
    if errCount == 1 then
      return firstErr
    end
    return errors.AggregateError.new(errs, "one or more disposers failed")
  end
  if not task then
    if errCount > 0 then
      return nil, collectedError(), true
    end
    return nil
  end
  return task:_next(function()
    if errCount > 0 then
      settle(false, collectedError())
    else
      settle(true)
    end
  end, function(reason)
    recordError(reason)
    settle(false, collectedError())
  end)
end

-- The disposers a component execution collects (returned, or yielded by an
-- iterator) form one entry of the fiber, drained in LIFO order one after
-- another, as the disposers of an effect are; the other entries of the
-- fiber are disposed concurrently with it.
local ApplyGroup = { __name = "cordis.ApplyGroup" }
ApplyGroup.__index = ApplyGroup
function ApplyGroup:__call()
  local fiber = self.fiber
  if rawequal(fiber._applyGroup, self) then
    fiber._applyGroup = nil
  end
  local list = self.list:clear()
  local f, resolve, reject = Future.withResolvers(self.host)
  local task, err, failed = drainSerial(self.host, list, function(ok, e)
    if ok then
      resolve(nil)
    else
      reject(e)
    end
  end)
  if task then
    return f
  end
  if failed then
    error(err, 0)
  end
end

-- an effect disposer: callable, awaitable, carries `[Context.effect]` meta
local Disposer = { __name = "cordis.EffectDisposer" }
Disposer.__index = Disposer
function Disposer:__call()
  return cleanups[self].request()
end
function Disposer:await()
  return cleanups[self].setup():await()
end
Disposer.__await = Disposer.await
-- `await dispose` / adoption by a Future: settles once setup finished, with
-- a plain disposer function
function Disposer.__future(self)
  return cleanups[self].setup()
end
M.Disposer = Disposer

local function emptyStack()
  return {}
end

function Fiber:constructor(parent, config, inject, runtime, options)
  options = options or {}
  local getOuterStack = options.getOuterStack or emptyStack
  self.parent = parent
  self.config = config
  self.inject = inject
  self.runtime = runtime
  self._options = options
  self.state = PENDING
  self.provisions = Set.new()
  self._hooks = {}
  self._disposables = DisposableList.new()
  self._revision = 0
  self._replaceSeq = 0
  self._store = proto.create(nil)
  local this = self

  local function collect(dispose)
    local group = this._applyGroup
    if not group then
      group = setmetatable({
        fiber = this,
        host = this.ctx.host,
        list = DisposableList.new(),
        [S.effect] = { label = "apply", children = {} },
      }, ApplyGroup)
      this._applyGroup = group
      this._disposables:push(group)
    end
    -- a yielded effect of this fiber moves into the group; an awaited effect
    -- yields its plain disposer, whose wrapper is the registered entry
    local child = cleanups[dispose]
    local target = child and child.wrapper or dispose
    this._disposables:delete(target)
    group.list:push(remember(this.ctx.host, this._scope, dispose), dispose)
    local m = rawequal(getmetatable(target), Disposer) and rawget(target, S.effect)
    if m then
      local children = group[S.effect].children
      children[#children + 1] = m
    end
  end

  if runtime then
    self.uid = parent.registry.counter
    self.ctx = parent:extend({ fiber = self })
    self.context = self.ctx
    -- the component runs in the context of `use()`
    self._scope = future.capture(parent.host)

    self._runner = {
      epoch = INACTIVE,
      getOuterStack = getOuterStack,
      execute = function(fiber)
        return fiber:_executeComponent()
      end,
      scope = self._scope,
      collect = collect,
    }

    -- the fiber gets its parent-owned disposer before it is published
    self.dispose = parent.fiber:effect(function()
      this._remove = runtime.fibers:push(this)
      return future.internal(function()
        this.uid = nil
        this._error = nil
        local host = this.ctx.host
        -- observers on the teardown path are isolated from one another
        this.context.events:_emitIsolated(function(err)
          this.ctx.logger:error(err)
        end, "internal/plugin", this)
        if this._options.dispose then
          local okDispose, errDispose = pcall(this._options.dispose, this)
          if not okDispose then
            pcall(function()
              this.ctx.logger:error(errDispose)
            end)
          end
        end
        -- a fiber disposed while its component is still applying cancels that
        -- task, where the host can cancel it (otherwise the unload waits for it, as upstream)
        local cancel = this._cancelApply
        if cancel then
          this._cancelApply = nil
          cancel()
        end
        local rt = this.runtime
        this._remove()
        injectIndex.remove(this)
        this._store = nil
        this._checkSeq = nil
        if rt.fibers:length() == 0 then
          this.ctx.registry:_unregister(rt)
        end
        local okEpoch, errEpoch = pcall(this._setEpoch, this, INACTIVE)
        -- a PENDING fiber can already own effects (an
        -- internal/plugin observer, `fiber.ctx:effect`). Its epoch was already
        -- INACTIVE, so `_setEpoch()` drove no transition: unload that
        -- pre-activation work explicitly before reporting disposal complete.
        -- (only then: without effects the transitions stay upstream's)
        if not this.inertia and this._disposables:length() > 0 then
          this:_updateState(function()
            this.inertia = this:_unload()
            return UNLOADING
          end)
        end
        -- `inertia` never rejects: `_reload` and `_unload` both log their
        -- own work errors. A rejection here would mean the logger itself
        -- failed, so let it propagate.
        local function drain()
          if this.inertia then
            return this.inertia:_next(drain)
          end
          -- `_setEpoch()` above returns early for a fiber that was not ACTIVE,
          -- so the cached state is not refreshed. Re-derive it now that
          -- `uid` is nil; the empty callback falls through to `_getState()`.
          this:_updateState(function() end)
        end
        local settled = Future.resolve(host, nil):_next(drain)
        if not okEpoch then
          return settled:_next(function()
            error(errEpoch, 0)
          end)
        end
        return settled
      end)
    end, "ctx.use()")

    -- index after runtime.fibers registration so runtime buckets and dispose stay aligned
    injectIndex.set(self, inject)

    local ok, err = pcall(function()
      this.context:emit("internal/plugin", this)
      for _, name in ipairs(proto.ownKeys(this.inject)) do
        this:_checkImpl(name)
      end
    end)
    if not ok then
      this.dispose()
      error(err, 0)
    end

    local ok2, err2 = pcall(this._refresh, this)
    if not ok2 then
      if this.uid ~= nil then
        -- `_error == nil` means "not failed": store a reasonless error as `null`
        this._error = err2 == nil and symbols.null or err2
      end
      pcall(function()
        this.ctx.logger:error(err2)
      end)
    end
  else
    self.uid = 0
    self.ctx = parent
    self.context = parent
    self.state = ACTIVE
    self.committed = proto.create(nil)
    self._runner = {
      epoch = "0",
      getOuterStack = getOuterStack,
      execute = function() end,
      collect = collect,
    }
    self.dispose = function()
      return this:restart()
    end
  end
end

function Fiber:leak(dispose)
  local fiber = self.ctx.fiber
  if fiber._disposables:delete(dispose) then
    return true
  end
  local group = fiber._applyGroup
  return group ~= nil and group.list:delete(dispose)
end

Fiber.__get.name = function(self)
  local fiber = self
  repeat
    if fiber.runtime and fiber.runtime.name then
      return fiber.runtime.name
    end
    fiber = fiber.parent.fiber
  until fiber == fiber.parent.fiber
  return "root"
end

Fiber.__get.error = function(self)
  return self._error
end

function Fiber.__tostring(self)
  return "Fiber <" .. self.name .. ">"
end

-- `await ctx.use(x)`
function Fiber.__await(self)
  return self:await():await()
end

-- adoption by a Future (`use()` results are thenables upstream)
function Fiber.__future(self)
  return self:await()
end

function Fiber:assertActive()
  if self.uid ~= nil then
    return
  end
  error(errors.CordisError.new("INACTIVE_EFFECT"), 2)
end

-- run the component: called by the fiber's runner, in the fiber's scope
function Fiber:_executeComponent()
  local callback = self.runtime.callback
  local cfg = self:_resolve(self.config)
  local host = self.ctx.host
  if trace.isConstructor(callback) then
    -- not `callback.new`: a class may define a method named `new`
    local instance = construct(callback, self.ctx, cfg)
    local hooks = instance and require("cordis.registry").initHooks(instance)
    for _, hook in ipairs(hooks or {}) do
      hook()
    end
    local init = instance and proto.get(instance, S.init, instance)
    if init then
      local res, cancel = future.callCancellable(host, init, instance)
      if cancel and self._runner._setCancel then
        self._runner._setCancel(cancel)
      end
      return res
    end
    return nil
  else
    local res, cancel = future.callCancellable(host, callback, self.ctx, cfg)
    if cancel and self._runner._setCancel then
      self._runner._setCancel(cancel)
    end
    return res
  end
end

function Fiber:_resolve(config)
  local function resolve(cfg)
    return self.context:waterfall("internal/config", self, function()
      return cfg
    end)
  end
  if self._options.config then
    return self._options.config(self, config, resolve)
  end
  return resolve(config)
end

function Fiber:_execute(runner)
  local oldEpoch = runner.epoch
  local host = self.ctx.host
  return trace.composeError(function()
    local function safeCollect(dispose)
      if proto.callable(dispose) and not symbols.isSymbol(dispose) then
        runner.collect(dispose)
      elseif not symbols.isNullable(dispose) then
        invalidEffect()
      end
    end
    local effect = runner.execute(self)
    local mt = getmetatable(effect)
    if effect == nil or rawequal(effect, symbols.null) then
      return nil
    elseif proto.callable(effect) and not symbols.isSymbol(effect) and not future.isFuture(effect) then
      -- a function first, as upstream: an effect disposer is callable and a thenable
      return runner.collect(effect)
    elseif future.isThenable(effect) then
      return Future.resolve(host, effect):_next(safeCollect)
    elseif rawequal(mt, Iter) then
      effect.fn(safeCollect, table.unpack(effect.args, 1, effect.args.n))
      return nil
    elseif rawequal(mt, AsyncIter) then
      local function runIter()
        -- force async stack trace
        future.tick(host)
        if runner.epoch ~= oldEpoch then
          return nil
        end
        -- close the iterator so that its finally blocks (`<close>` variables) run
        local ok, err = pcall(effect.fn, function(dispose)
          safeCollect(dispose)
          if runner.epoch ~= oldEpoch then
            error(ABORT, 0)
          end
        end, table.unpack(effect.args, 1, effect.args.n))
        if not ok and not rawequal(err, ABORT) then
          error(err, 0)
        end
      end
      if runner.scope then
        local f, cancel = future.start(host, runner.scope, runIter)
        if cancel and runner._setCancel then
          runner._setCancel(cancel)
        end
        return f
      end
      local f, resolve, reject = Future.withResolvers(host)
      -- the iterator body runs in the context of its effect
      future.spawnIn(host, nil, function()
        local ok, err = pcall(runIter)
        if ok then
          resolve(nil)
        else
          reject(err)
        end
      end)
      return f
    else
      invalidEffect()
    end
  end, runner.getOuterStack)
end

local CLOSE_MT = {
  __close = function(guard)
    guard[1]()
  end,
}

function Fiber:effect(execute, lbl)
  lbl = lbl or "anonymous"
  self:assertActive()
  -- effects created during unload would escape the unload snapshot
  if self.state == UNLOADING then
    error(errors.CordisError.new("INACTIVE_EFFECT"), 2)
  end
  local this = self
  local host = self.ctx.host

  local disposables = {}
  local wrapper = setmetatable({}, Disposer)
  local cleanup = { wrapper = wrapper }
  local unregister, runner
  local resolveCompletion, rejectCompletion
  local started = false
  local function reserve()
    if not cleanup.inFlight then
      cleanup.inFlight, resolveCompletion, rejectCompletion = Future.withResolvers(host)
    end
    return cleanup.inFlight
  end
  local function finish(ok, reason)
    local settle = ok and resolveCompletion or rejectCompletion
    unregister()
    unregister = nil
    cleanup.inFlight, resolveCompletion, rejectCompletion = nil, nil, nil
    settle(reason)
  end
  local function dispose()
    -- Rollback and a request made during setup can both arrive here.
    if started then
      return cleanup.inFlight
    end
    started = true
    runner.epoch = false
    local barrier = reserve()
    local list = disposables
    disposables = {}
    local task, err, failed = drainSerial(host, list, finish)
    if not task then
      if failed then
        finish(false, err)
        error(err, 0)
      end
      finish(true)
      return nil
    end
    return barrier
  end

  local meta = { label = lbl, children = {} }
  -- disposers collected by this effect run in this context
  local scope = future.capture(host)
  runner = {
    execute = function()
      return future.call(host, execute)
    end,
    epoch = true,
    scope = scope,
    collect = function(d)
      local child = cleanups[d]
      if child == cleanup then
        return
      end
      if child and not rawequal(child.wrapper, d) then
        this._disposables:delete(child.wrapper)
      end
      disposables[#disposables + 1] = remember(host, scope, d)
      this._disposables:delete(d)
      local target = child and child.wrapper or d
      local m
      if rawequal(getmetatable(target), Disposer) then
        m = rawget(target, S.effect)
      elseif type(target) == "table" then
        m = proto.get(target, S.effect, target)
      end
      if m then
        meta.children[#meta.children + 1] = m
      end
    end,
    getOuterStack = trace.buildOuterStack(),
  }

  local task
  local settingUp = true
  local function afterTask()
    local completion = reserve()
    task:_next(dispose, dispose)
    return completion
  end

  local publicCalled = false
  local setupPending = true
  local setupFailed = false
  local setupError = nil
  local function wrapPublic(completion)
    local f, resolvePublic, rejectPublic = Future.withResolvers(host)
    completion:_next(function(v)
      if setupFailed then
        rejectPublic(setupError)
      else
        resolvePublic(v)
      end
    end, function(e)
      if setupFailed then
        rejectPublic(setupError)
      else
        rejectPublic(e)
      end
    end)
    return f
  end

  rawset(wrapper, S.effect, meta)
  cleanup.join = function()
    if cleanup.inFlight then
      -- the joiner (an unloading owner, an outer effect) reports its failure
      cleanup.joined = true
      return cleanup.inFlight
    end
    if not runner.epoch then
      return nil
    end
    runner.epoch = false
    if settingUp then
      cleanup.joined = true
      return reserve()
    end
    if task then
      cleanup.joined = true
      return afterTask()
    end
    return dispose()
  end
  cleanup.request = function()
    if publicCalled then
      return nil
    end
    if setupFailed or (setupPending and not runner.epoch and cleanup.inFlight) then
      publicCalled = true
      if cleanup.inFlight then
        return wrapPublic(cleanup.inFlight)
      end
      return Future.reject(host, setupError)
    end
    if not runner.epoch then
      return nil
    end
    publicCalled = true
    runner.epoch = false
    if settingUp then
      return wrapPublic(reserve())
    end
    if task then
      return wrapPublic(afterTask())
    end
    return dispose()
  end
  local function disposeAsync()
    if publicCalled then
      return nil
    end
    if setupFailed then
      publicCalled = true
      if cleanup.inFlight then
        return wrapPublic(cleanup.inFlight)
      end
      return Future.reject(host, setupError)
    end
    if not runner.epoch then
      return nil
    end
    publicCalled = true
    return dispose()
  end
  cleanups[wrapper], cleanups[disposeAsync] = cleanup, cleanup
  cleanup.setup = function()
    return Future.resolve(host, task):_next(function()
      return disposeAsync
    end)
  end

  -- register the wrapper before running setup
  unregister = self._disposables:push(wrapper)

  -- roll back what setup collected. A failing rollback never replaces the
  -- setup error; it is reported here unless a joiner (an unloading owner, an
  -- outer effect) already reports the failure of the cleanup it waits for.
  local function reportRollback(err)
    if not cleanup.joined then
      pcall(function()
        this.ctx.logger:error(err)
      end)
    end
  end
  local function rollback()
    local okDispose, barrier = pcall(dispose)
    if not okDispose then
      reportRollback(barrier)
    elseif barrier then
      barrier:_catch(reportRollback)
    end
  end

  local ok, result
  do
    -- the task running setup may be closed while setup is suspended (a
    -- cancelled apply): `pcall` then never returns, so settle the cleanup
    -- (and what setup collected) here, or a join waits for it forever
    local returned = false
    local _ <close> = setmetatable({
      function()
        if returned then
          return
        end
        settingUp = false
        setupPending = false
        rollback()
      end,
    }, CLOSE_MT)
    ok, result = pcall(self._execute, self, runner)
    returned = true
  end
  settingUp = false
  if not ok then
    setupPending = false
    -- an unload that started during setup waits for this rollback, whether
    -- or not it succeeds
    rollback()
    error(result, 0)
  end
  task = result

  -- prevent unhandled rejection — both from `task` itself and from the
  -- disposer chain if it fails to settle cleanly.
  if task then
    task
      :_next(function()
        setupPending = false
      end, function(err)
        setupPending = false
        setupFailed = true
        setupError = err
        return dispose()
      end)
      :_catch(reportRollback)
  else
    setupPending = false
  end

  if cleanup.inFlight and not started then
    if task then
      afterTask()
    else
      -- A disposal request during setup already owns the completion.
      pcall(dispose)
    end
  end
  return wrapper
end

function Fiber:getEffects()
  local r = {}
  local n = 0
  local list = self._disposables
  local head = list.head
  if head then
    local node = head._tail
    while node do
      local d = node.v
      local m
      if rawequal(getmetatable(d), Disposer) then
        m = rawget(d, S.effect)
      elseif type(d) == "table" then
        m = proto.get(d, S.effect, d)
      end
      if m then
        n = n + 1
        r[n] = m
      end
      node = node.prev
    end
  end
  local node = list.tail._head
  while node do
    local d = node.v
    local m
    if rawequal(getmetatable(d), Disposer) then
      m = rawget(d, S.effect)
    elseif type(d) == "table" then
      m = proto.get(d, S.effect, d)
    end
    if m then
      n = n + 1
      r[n] = m
    end
    node = node.next
  end
  return r
end

function Fiber:pending()
  local out = {}
  if not self.inject or self.uid == nil then
    return out
  end
  for _, name in ipairs(proto.ownKeys(self.inject)) do
    if not self._store or self._store[name] == nil then
      out[#out + 1] = name
    end
  end
  return out
end

function Fiber:_getState()
  if self.uid == nil then
    return DISPOSED
  end
  if self._error ~= nil then
    return FAILED
  end
  if self._runner.epoch ~= INACTIVE then
    return ACTIVE
  end
  return PENDING
end

local function notifyProvisions(self)
  if self.provisions:size() == 0 then
    return
  end
  local errs
  for impl in self.provisions:pairs() do
    if self.ctx.reflect.store[impl.isolate] == impl then
      local ok, err = pcall(function()
        self.ctx:isolate(impl.name, impl.isolate).reflect:notify({ impl.name })
      end)
      if not ok then
        errs = errs or {}
        errs[#errs + 1] = err
      end
    end
  end
  if errs then
    error(#errs == 1 and errs[1] or errors.AggregateError.new(errs, "one or more provisions failed to notify"), 0)
  end
end

function Fiber:_updateState(callback)
  local oldState = self.state
  local s = callback()
  if s == nil then
    s = self:_getState()
  end
  self.state = s
  if oldState == self.state then
    return
  end
  if oldState == ACTIVE then
    local ok1, err1 = pcall(notifyProvisions, self)
    -- FIXME internal/fiber-info
    -- a listener cannot interrupt the transition that published the state
    local ok2, err2 = pcall(self.context.emit, self.context, "internal/status", self, oldState)
    if not ok2 then
      pcall(function()
        self.ctx.logger:error(err2)
      end)
    end
    if not ok1 then
      error(err1, 0)
    end
    return
  end
  -- FIXME internal/fiber-info
  -- a listener cannot interrupt the transition that published the state
  local ok, err = pcall(self.context.emit, self.context, "internal/status", self, oldState)
  if not ok then
    pcall(function()
      self.ctx.logger:error(err)
    end)
  end
  if self.state == ACTIVE then
    notifyProvisions(self)
  end
end

function Fiber:_checkImpl(name)
  local store = self._store
  if self.uid == nil or not store then
    return
  end
  self._checkSeq = self._checkSeq or {}
  local seq = (self._checkSeq[name] or 0) + 1
  self._checkSeq[name] = seq
  local function stale()
    return self.uid == nil or not rawequal(self._store, store) or self._checkSeq[name] ~= seq
  end
  local impl = self.ctx.reflect:getImpl(name, true)
  if stale() then
    return
  end
  if not impl then
    return proto.delete(store, name)
  end
  if impl.check then
    local ok, passed =
      pcall(future.runSync, impl.ctx.host, impl.scope, impl.check, trace.getTraceable(self.ctx, impl.value))
    if stale() then
      return
    end
    if not ok then
      pcall(function()
        impl.ctx.logger:error(passed)
      end)
      if stale() then
        return
      end
      return proto.delete(store, name)
    end
    if not passed then
      return proto.delete(store, name)
    end
    local current = self.ctx.reflect:getImpl(name, true)
    if stale() then
      return
    end
    if current ~= impl then
      if not current then
        return proto.delete(store, name)
      end
      return self:_checkImpl(name)
    end
  end
  store[name] = impl
end

function Fiber:_replace(runtime, inject)
  if self.uid == nil then
    return
  end
  local seq = self._replaceSeq + 1
  self._replaceSeq = seq
  if runtime ~= self.runtime then
    self._remove()
    self._remove = runtime.fibers:push(self)
    self.runtime = runtime
  end
  self.inject = inject
  injectIndex.set(self, inject)
  -- `locate` reads runtime and inject
  resolveEpoch.bump()
  local okReplace, errReplace = pcall(self.context.emit, self.context, "internal/replace", self)
  if self.uid == nil or self.runtime ~= runtime or self._replaceSeq ~= seq then
    if not okReplace then
      error(errReplace, 0)
    end
    return
  end
  self._store = proto.create(nil)
  self._checkSeq = nil
  for _, name in ipairs(proto.ownKeys(self.inject)) do
    self:_checkImpl(name)
  end
  if self.uid == nil or self.runtime ~= runtime or self._replaceSeq ~= seq then
    if not okReplace then
      error(errReplace, 0)
    end
    return
  end
  self._error = nil
  self._revision = self._revision + 1
  local okRefresh, errRefresh = pcall(self._refresh, self)
  if not okReplace and not okRefresh then
    error(
      errors.AggregateError.new({
        errReplace == nil and symbols.null or errReplace,
        errRefresh == nil and symbols.null or errRefresh,
      }, "one or more observers failed"),
      0
    )
  elseif not okReplace then
    error(errReplace, 0)
  elseif not okRefresh then
    error(errRefresh, 0)
  end
end

function Fiber:_refresh()
  if self.uid == nil then
    return
  end
  local keys = proto.ownKeys(self.inject)
  local n = #keys
  if n == 0 then
    self:_setEpoch(tostring(self._revision))
    return
  end
  if n == 1 then
    local impl = self._store[keys[1]]
    self:_setEpoch(impl and (self._revision .. ":" .. impl.uid) or INACTIVE)
    return
  end
  local parts = { self._revision }
  for i = 1, n do
    local impl = self._store[keys[i]]
    if not impl then
      self:_setEpoch(INACTIVE)
      return
    end
    parts[i + 1] = impl.uid
  end
  self:_setEpoch(table.concat(parts, ":", 1, n + 1))
end

function Fiber:_setEpoch(epoch)
  local oldEpoch = self._runner.epoch
  if epoch == oldEpoch then
    return
  end
  -- a failed fiber only recovers through update(), which clears _error
  if self._error ~= nil then
    return
  end
  self._runner.epoch = epoch
  if self.inertia then
    return
  end
  self:_updateState(function()
    if epoch ~= INACTIVE and oldEpoch == INACTIVE then
      self.inertia = self:_reload()
      return LOADING
    else
      self.inertia = self:_unload()
      return UNLOADING
    end
  end)
end

function Fiber:_reload()
  local host = self.ctx.host
  self.committed = proto.create(nil, self._store)
  resolveEpoch.bump() -- `locate` reads committed
  for _, name in ipairs(proto.ownKeys(self.committed)) do
    local impl = self.committed[name]
    if impl.ctx.fiber ~= self then
      impl.dependents:add(self)
    end
  end
  local oldEpoch = self._runner.epoch
  local cancelledByDispose = false
  -- one job hop before executing, like upstream's `await Promise.resolve()`
  return Future.resolve(host, nil)
    :_next(function()
      if self._runner.epoch == oldEpoch then
        -- the component (and the effect shapes it returns, which
        -- run user code) runs in the context of `use()`, not in the drainer
        local function execute()
          return self:_execute(self._runner)
        end
        -- in a drainer the component starts as its own task; keep its
        -- canceller while it runs (dispose of a LOADING fiber cancels it)
        if self._scope and future.inDrainer() then
          local outerCancel, innerCancel
          local function cancelAll()
            if outerCancel and outerCancel() then
              cancelledByDispose = true
              return true
            end
            if innerCancel and innerCancel() then
              cancelledByDispose = true
              return true
            end
            return false
          end
          self._cancelApply = cancelAll
          self._runner._setCancel = function(fn)
            if rawequal(self._cancelApply, cancelAll) then
              innerCancel = fn
            end
          end
          local f, cancel = future.start(host, self._scope, execute)
          outerCancel = cancel
          local function clearCancel()
            if rawequal(self._cancelApply, cancelAll) then
              self._cancelApply = nil
            end
            self._runner._setCancel = nil
          end
          return f:_next(function(v)
            clearCancel()
            return v
          end, function(err)
            clearCancel()
            error(err, 0)
          end)
        end
        return future.run(host, self._scope, execute)
      end
    end)
    :_next(function() end, function(err)
      -- only disposal-induced cancellation is suppressed per docs/deviations.md;
      -- a live fiber whose initialization rejects with CANCELLED must still fail
      if rawequal(err, future.CANCELLED) and cancelledByDispose then
        return
      end
      -- A superseded load still needs cleanup, but cannot fail the new target.
      if self.uid ~= nil and self._runner.epoch == oldEpoch then
        -- `_error == nil` means "not failed": store a reasonless rejection as `null`
        self._error = err == nil and symbols.null or err
        self._runner.epoch = INACTIVE
      end
      -- impl guarantees that the error is non-null (?)
      pcall(function()
        self.ctx.logger:error(err)
      end)
    end)
    :_next(function()
      self:_updateState(function()
        if self._runner.epoch == oldEpoch then
          self.inertia = nil
        else
          self.inertia = self:_unload()
          return UNLOADING
        end
      end)
    end)
end

function Fiber:_unload()
  local host = self.ctx.host
  -- every caller publishes UNLOADING through `_updateState()` once this
  -- returns, but `check()` below already disposes descendant dependents:
  -- they must observe this fiber leaving ACTIVE (`_updateState()` captured
  -- the old state before calling back here)
  self.state = UNLOADING
  local f, resolve, reject = Future.withResolvers(host)

  local function finish()
    -- release the providers waiting for this fiber to unload
    if self.committed then
      for _, name in ipairs(proto.ownKeys(self.committed)) do
        local impl = self.committed[name]
        if impl.dependents:delete(self) and impl.dependents:size() == 0 then
          if impl.release then
            impl.release()
          end
          local rel = impl.ctx.fiber._release
          if rel then
            rel()
          end
        end
      end
    end
    self.committed = nil
    resolveEpoch.bump() -- `locate` reads committed
    self:_updateState(function()
      if self._runner.epoch == INACTIVE then
        self.inertia = nil
      else
        self.inertia = self:_reload()
        return LOADING
      end
    end)
  end

  local function teardown()
    self._release = nil
    -- Disposers are started in the reverse order of registration and run
    -- concurrently; the order does not make one teardown wait for another.
    -- Effects that depend on one another use an effect iterator or a service.
    local list = self._disposables:clear()
    local tasks = {}
    for i = #list, 1, -1 do
      local d = list[i]
      -- one job hop before the disposer starts, like upstream's
      -- `await Promise.resolve()`; ordering against other teardown work
      -- (e.g. a provision withdrawn by a sibling disposer) depends on it
      tasks[#tasks + 1] = Future.resolve(host, nil)
        :_next(function()
          return trace.composeError(function()
            return callDisposer(host, d)
          end, self._runner.getOuterStack)
        end)
        :_catch(function(err)
          pcall(function()
            self.ctx.logger:error(err)
          end)
        end)
    end
    Future.all(host, tasks)
      :_next(function()
        finish()
        resolve(nil)
      end)
      :_catch(reject)
  end

  local function isDescendant(fiber, ancestor)
    local cur = fiber
    while cur do
      if rawequal(cur, ancestor) then
        return true
      end
      local nextFiber = cur.parent and cur.parent.fiber
      if not nextFiber or rawequal(nextFiber, cur) then
        return false
      end
      cur = nextFiber
    end
    return false
  end

  -- Dependents are notified when this fiber leaves ACTIVE, but may still
  -- access its services during their own teardown, so the effects of this
  -- fiber are only disposed after every dependent has unloaded.
  local function check()
    if self.uid == nil then
      local toDispose = {}
      for impl in self.provisions:pairs() do
        for dep in impl.dependents:pairs() do
          if dep.uid ~= nil and isDescendant(dep, self) then
            toDispose[#toDispose + 1] = dep
          end
        end
      end
      for _, dep in ipairs(toDispose) do
        if dep.uid ~= nil then
          local ok, err = pcall(dep.dispose, dep)
          if not ok then
            pcall(function()
              self.ctx.logger:error(err)
            end)
          end
        end
      end
    end
    for impl in self.provisions:pairs() do
      if impl.dependents:size() > 0 then
        local released, release = Future.withResolvers(host)
        self._release = release
        released:_next(check):_catch(reject)
        return
      end
    end
    teardown()
  end
  check()
  return f
end

function Fiber:await()
  local host = self.ctx.host
  local this = self
  local f, _, reject = Future.withResolvers(host)
  local function loop()
    if this.inertia then
      this.inertia:_next(loop, reject)
    elseif this._error ~= nil then
      reject(this._error)
    else
      -- the fiber itself is a thenable: fulfill without adopting it again
      future.fulfill(f, this)
    end
  end
  Future.resolve(host, nil):_next(loop)
  return f
end

function Fiber:restart()
  local fiber = self.ctx.fiber
  local host = self.ctx.host
  local ok, err = pcall(function()
    fiber:assertActive()
    fiber._revision = fiber._revision + 1
    fiber:_refresh()
  end)
  if not ok then
    return Future.reject(host, err)
  end
  return fiber:await():_next(function() end)
end

local function makeUpdateGate(task)
  return { done = false, task = task }
end

local releaseUpdateGate

local function ensureUpdateFuture(fiber, gate, host, cycleErr)
  if not gate.future then
    local f, resolve = Future.withResolvers(host)
    gate.future = f
    gate.resolve = resolve
    future.watchCycle(f, function()
      releaseUpdateGate(fiber, gate)
    end)
    f._drainOnAwait = function(waiterCo)
      if gate.syncCo and rawequal(waiterCo or coroutine.running(), gate.syncCo) then
        f._drainOnAwait = nil
        releaseUpdateGate(fiber, gate)
        return true
      end
      return false
    end
    if gate.task then
      future.addWaitDep(f, gate.task, cycleErr)
    end
    if gate.syncCo then
      future.addWaitDep(f, gate.syncCo, cycleErr)
    end
  end
  return gate.future
end

releaseUpdateGate = function(fiber, gate)
  if gate.done then
    return
  end
  gate.done = true
  if rawequal(fiber._updateTail, gate) then
    fiber._updateTail = nil
  end
  local f = gate.future
  if f then
    future.unwatchCycle(f)
    f._drainOnAwait = nil
    if gate.syncCo then
      future.removeWaitDep(f, gate.syncCo)
    end
    if gate.task then
      future.removeWaitDep(f, gate.task)
    end
  end
  gate.syncCo = nil
  gate.task = nil
  if gate.resolve then
    gate.resolve(nil)
  end
end

local applyUpdate

-- run `run(gate)` once the update holding `prev` released it
local function queueUpdate(fiber, host, prev, run)
  local cycleErr = errors.Error.new("cannot await a re-entrant fiber update")
  local gate = makeUpdateGate(nil)
  fiber._updateTail = gate
  local prevFut = ensureUpdateFuture(fiber, prev, host, cycleErr)
  local out
  out = prevFut:next(function()
    local ok, res = pcall(run, gate)
    if not ok then
      releaseUpdateGate(fiber, gate)
      error(res, 0)
    end
    return res
  end)
  if not gate.done and not gate.syncCo then
    gate.task = out
    if gate.future then
      future.addWaitDep(gate.future, out, cycleErr)
    end
  end
  return out
end

local function runUpdate(fiber, host, config, noSave, queuedGate)
  fiber:assertActive()
  if not fiber.runtime then
    error(errors.Error.new("cannot update config on root fiber"), 2)
  end
  -- `_resolve()` may yield: requests are ordered when they start, but only a
  -- request whose config resolved claims a generation, so an invalid newer
  -- update cannot supersede a valid older one
  local myReq = (fiber._updateReq or 0) + 1
  fiber._updateReq = myReq
  local resolved = fiber:_resolve(config)
  -- an update holding the gate may have started while this one resolved
  -- its config: queue behind it
  if not queuedGate then
    local prev = fiber._updateTail
    if prev and not prev.done and (fiber._updateGenReq or 0) <= myReq then
      fiber:assertActive()
      return queueUpdate(fiber, host, prev, function(gate)
        return applyUpdate(fiber, host, config, resolved, noSave, gate, myReq)
      end)
    end
  end
  return applyUpdate(fiber, host, config, resolved, noSave, queuedGate, myReq)
end

applyUpdate = function(fiber, host, config, resolved, noSave, queuedGate, myReq)
  -- the fiber may have been disposed, or finished loading, meanwhile
  fiber:assertActive()
  if (fiber._updateGenReq or 0) > myReq then
    if queuedGate then
      releaseUpdateGate(fiber, queuedGate)
    end
    return fiber:await():_next(function() end)
  end
  local myGen = (fiber._updateGen or 0) + 1
  fiber._updateGen = myGen
  fiber._updateGenReq = myReq
  local loaded = fiber._runner.epoch ~= INACTIVE
  local gate = queuedGate
  if not gate or gate.done then
    gate = makeUpdateGate(nil)
    fiber._updateTail = gate
  end
  local co = coroutine.running()
  local prevTask = gate.task
  gate.task = nil
  gate.syncCo = co
  if gate.future then
    if prevTask then
      future.removeWaitDep(gate.future, prevTask)
    end
    future.addWaitDep(
      gate.future,
      co,
      gate.future._waitCycleErr or errors.Error.new("cannot await a re-entrant fiber update")
    )
  end
  local syncDone = false
  local _ <close> = setmetatable({
    function()
      if not syncDone then
        releaseUpdateGate(fiber, gate)
      end
    end,
  }, CLOSE_MT)
  if not noSave and fiber._options.commit then
    fiber._options.commit(fiber, config)
  end
  if fiber._updateGen ~= myGen then
    return fiber:await():_next(function() end)
  end
  fiber.config = config
  fiber._error = nil
  local restarted = false
  local function restart()
    restarted = true
    releaseUpdateGate(fiber, gate)
    if fiber._updateGen ~= myGen then
      return fiber:await():_next(function() end)
    end
    return fiber:restart()
  end
  local result
  if loaded then
    result = fiber.context:waterfall(fiber, "internal/update", resolved, restart)
  else
    result = restart()
  end
  gate.syncCo = nil
  if gate.future then
    future.removeWaitDep(gate.future, co)
  end
  -- a listener may veto the restart, in which case there is nothing to await
  if result == nil then
    return nil
  end
  local task = Future.resolve(host, result)
  if
    not restarted
    and task._state == 0
    and not gate.done
    and fiber._updateGen == myGen
    and not (gate.future and future.dependsOn(task, gate.future))
  then
    gate.task = task
    if gate.future then
      future.addWaitDep(
        gate.future,
        task,
        gate.future._waitCycleErr or errors.Error.new("cannot await a re-entrant fiber update")
      )
    end
    local function release()
      releaseUpdateGate(fiber, gate)
    end
    syncDone = true
    task:_next(release, release)
  end
  return task
end

function Fiber:update(config, noSave)
  local fiber = self.ctx.fiber
  fiber:assertActive()
  local host = self.ctx.host
  local prev = fiber._updateTail
  if prev and not prev.done then
    return queueUpdate(fiber, host, prev, function(gate)
      return runUpdate(fiber, host, config, noSave, gate)
    end)
  end
  return runUpdate(fiber, host, config, noSave, nil)
end

M.INACTIVE = INACTIVE
return M
