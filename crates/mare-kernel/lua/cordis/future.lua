-- Future: the Lua counterpart of a JS Promise (deviation D1).
--
-- A Future is bound to a `cordis.Host`. Reactions (`next` / `catch` / `finally`)
-- never run synchronously inside `resolve` / `reject`: they are queued on a
-- per-host job queue that is drained by a host task, like JS microtasks.
-- `await` blocks the current host task; it must be called inside a task.
local M = {}

local PENDING, FULFILLED, REJECTED = 0, 1, 2

---@class cordis.Future
local Future = {}
Future.__index = Future
Future.__name = "cordis.Future"
M.Future = Future

local function isFuture(x)
  return getmetatable(x) == Future
end
Future.is = isFuture
M.isFuture = isFuture

-- per-host job queue ---------------------------------------------------------

local queues = setmetatable({}, { __mode = "k" })

-- extension X1 (fidelity B2-1): the host a context or a Future exposes is a
-- facade whose `spawn` starts work in the caller's own context, never in the
-- host's root context; only this module reaches the real host (the job queue's
-- own tasks), through this private map
local realHosts = setmetatable({}, { __mode = "k" })

local function root(host)
  return realHosts[host] or host
end

---The facade of `host` for contexts and Futures (idempotent). Without
---`capture` its `spawn` is the host's; with it, `spawn` runs in the caller's
---captured context.
function M.facade(host)
  if realHosts[host] then
    return host
  end
  local capture = host.capture
  local facade = {
    latch = host.latch,
    sleep = host.sleep,
    now = host.now,
    capture = capture,
    spawn = capture and function(fn)
      capture().spawn(fn)
    end or host.spawn,
  }
  realHosts[facade] = host
  return facade
end

-- Tasks spawned by the library remember their host (see `M.spawn`).
local taskHosts = setmetatable({}, { __mode = "k" })

-- Run `fn` after the current synchronous segment, even on a host whose `spawn`
-- starts tasks eagerly: the task first waits on a latch that is opened only
-- after `spawn` returns, and opening a latch never resumes waiters inline.
local function defer(host, fn)
  local latch = host.latch()
  root(host).spawn(function()
    taskHosts[coroutine.running()] = host
    latch:wait()
    fn()
  end)
  latch:open()
end
M.defer = defer

-- the queue each running drainer task is draining
local drainers = setmetatable({}, { __mode = "k" })

local function startDrainer(host, q)
  q.scheduled = true
  defer(host, function()
    local me = coroutine.running()
    q.drainer = me
    drainers[me] = q
    while q.head <= q.tail do
      local j = q[q.head]
      q[q.head] = nil
      q.head = q.head + 1
      local ok, err = pcall(j)
      if not ok then
        -- report like an uncaught error of its own task; the queue goes on
        root(host).spawn(function()
          error(err, 0)
        end)
      end
      -- the job blocked and handed the queue over to a new drainer
      if q.drainer ~= me then
        return
      end
    end
    drainers[me] = nil
    q.drainer = nil
    q.scheduled = false
  end)
end

local function enqueueJob(host, job)
  local q = queues[host]
  if not q then
    q = { head = 1, tail = 0, scheduled = false, host = host }
    queues[host] = q
  end
  q.tail = q.tail + 1
  q[q.tail] = job
  if not q.scheduled then
    startDrainer(host, q)
  end
end

-- Called before the current task blocks: if it is draining a job queue (of
-- whichever host), hand that queue over to a fresh drainer so that its pending
-- jobs are not starved.
local function release()
  local me = coroutine.running()
  local q = drainers[me]
  if q and q.drainer == me then
    drainers[me] = nil
    q.drainer = nil
    startDrainer(q.host, q)
  end
end
M.release = release
M.queueMicrotask = enqueueJob

-- extension X1: execution contexts -------------------------------------------

---The execution context of the running code, if the host has `capture`
---(extension X1): `host.capture() -> scope`, where `scope.run(fn, ...)` calls
---`fn` right away in the captured context and returns its results (the
---caller waits), and `scope.spawn(fn)` starts `fn` as a task in that context.
function M.capture(host)
  local capture = host.capture
  if capture then
    return capture()
  end
end

---Is the running task one of the library's job-queue drainers?
function M.inDrainer()
  return drainers[coroutine.running()] ~= nil
end

---Call a user callback at a point upstream calls it synchronously (listeners
---of emit / bail / waterfall): in the context it was registered in.
function M.runSync(host, scope, fn, ...)
  if scope == nil then
    return M.call(host, fn, ...)
  end
  local args = table.pack(...)
  return scope.run(function()
    return M.call(host, fn, table.unpack(args, 1, args.n))
  end)
end

---Run a user callback that was handed to the library when `scope` was
---captured and is invoked later (a component, a disposer, a reaction). Without
---a scope (a host without `capture`) it runs inline, as before. Outside a
---drainer it runs through `scope.run`, keeping upstream's synchronous result.
---Inside a drainer it runs as its own task in the captured context and a Future
---of its result is returned: a drainer only runs library bookkeeping, so a
---callback that blocks natively holds up nothing but itself.
function M.run(host, scope, fn, ...)
  if scope == nil then
    return M.call(host, fn, ...)
  end
  if not drainers[coroutine.running()] then
    return M.runSync(host, scope, fn, ...)
  end
  return M.start(host, scope, fn, ...)
end

-- extension X3: the rejection reason of a cancelled task's Future
M.CANCELLED = setmetatable({}, {
  __tostring = function()
    return "cordis: task cancelled"
  end,
})

---Start a user callback as its own task in `scope` and return a Future of its
---result (with `scope` nil: call it inline, as `M.call`). Extension X3: when the
---scope's `spawn` returns a handle with `cancel`, a second value is returned, a
---function that cancels the task if it has started and not finished, and then
---rejects the Future with `M.CANCELLED`.
function M.start(host, scope, fn, ...)
  if scope == nil then
    return M.call(host, fn, ...)
  end
  local args = table.pack(...)
  local f, resolve, reject = Future.withResolvers(host)
  local started, done = false, false
  local handle = scope.spawn(function()
    started = true
    taskHosts[coroutine.running()] = host
    local ok, result = pcall(M.call, host, fn, table.unpack(args, 1, args.n))
    done = true
    if ok then
      resolve(result)
    else
      reject(result)
    end
  end)
  if type(handle) == "table" and type(handle.cancel) == "function" then
    -- only a task that started and is suspended part-way is cancelled; one that has not
    -- started yet runs as upstream would (returns whether it cancelled)
    return f,
      function()
        if not started or done then
          return false
        end
        handle.cancel()
        reject(M.CANCELLED)
        return true
      end
  end
  return f
end

-- functions the library itself hands to its effects (bookkeeping disposers):
-- they are not user callbacks and keep running inline
local internals = setmetatable({}, { __mode = "k" })

---Mark `fn` as library-internal (see `M.run`); returns `fn`.
function M.internal(fn)
  internals[fn] = true
  return fn
end

function M.isInternal(fn)
  return internals[fn] == true
end

---A Future settled one hop later. Without `capture` that is one job hop; with
---it, one host task turn, because user callbacks invoked from the job queue
---then start as tasks: a continuation that must come after such callbacks
---started (upstream: after their microtask) waits for a task turn too.
function M.hop(host)
  if not host.capture then
    return Future.resolve(host, nil)
  end
  local f, resolve = Future.withResolvers(host)
  M.spawn(host, function()
    resolve(nil)
  end)
  return f
end

---Spawn `fn` as a task in `scope` (or as a plain library task without one).
function M.spawnIn(host, scope, fn)
  if scope == nil then
    return M.spawn(host, fn)
  end
  scope.spawn(function()
    taskHosts[coroutine.running()] = host
    fn()
  end)
end

-- construction ----------------------------------------------------------------

local function settle(self, state, value)
  if self._state ~= PENDING then
    return
  end
  self._state = state
  self._value = value
  local reactions = self._reactions
  self._reactions = nil
  for _, r in ipairs(reactions) do
    enqueueJob(self._host, function()
      r(state, value)
    end)
  end
end

local function subscribe(self, reaction)
  if self._state == PENDING then
    table.insert(self._reactions, reaction)
  else
    local state, value = self._state, self._value
    enqueueJob(self._host, function()
      reaction(state, value)
    end)
  end
end

local function resolveWith(self, value)
  if self._state ~= PENDING or self._locked then
    return
  end
  if value == self then
    return settle(self, REJECTED, "cannot resolve a future with itself")
  end
  if isFuture(value) then
    self._locked = true
    self._handled = true
    value._handled = true
    subscribe(value, function(state, v)
      settle(self, state, v)
    end)
    return
  end
  -- thenables (fibers, effect disposers): `__future(x)` gives the Future to
  -- adopt; its value is taken as is, so a fiber resolving to itself is fine
  local toFuture = type(value) == "table" and getmetatable(value)
  toFuture = type(toFuture) == "table" and toFuture.__future
  if toFuture then
    self._locked = true
    local ok, fut = pcall(toFuture, value)
    if not ok then
      return settle(self, REJECTED, fut)
    end
    fut._handled = true
    subscribe(fut, function(state, v)
      settle(self, state, v)
    end)
    return
  end
  settle(self, FULFILLED, value)
end

---Is `x` a Future or a thenable (`__future` metamethod)?
local function isThenable(x)
  if isFuture(x) then
    return true
  end
  local mt = type(x) == "table" and getmetatable(x)
  return type(mt) == "table" and mt.__future ~= nil
end
M.isThenable = isThenable

local function rejectWith(self, reason)
  if self._state ~= PENDING or self._locked then
    return
  end
  settle(self, REJECTED, reason)
end

local function create(host)
  assert(type(host) == "table" and host.spawn and host.latch, "Future requires a cordis.Host")
  return setmetatable({ _host = host, _state = PENDING, _reactions = {} }, Future)
end

---Create a pending future and its resolvers (`Promise.withResolvers`).
function Future.withResolvers(host)
  local f = create(host)
  return f, function(v)
    resolveWith(f, v)
  end, function(r)
    rejectWith(f, r)
  end
end

---`new Promise(executor)`: the executor runs synchronously; an error rejects.
function Future.new(host, executor)
  local f, resolve, reject = Future.withResolvers(host)
  local ok, err = pcall(executor, resolve, reject)
  if not ok then
    reject(err)
  end
  return f
end

function Future.resolve(host, value)
  if isFuture(value) then
    return value
  end
  local f = create(host)
  resolveWith(f, value)
  return f
end

---Fulfill `f` with `value` as is (no adoption of thenables); for thenables
---whose own Future resolves to themselves.
function M.fulfill(f, value)
  settle(f, FULFILLED, value)
end

function Future.reject(host, reason)
  local f = create(host)
  settle(f, REJECTED, reason)
  return f
end

-- chaining --------------------------------------------------------------------

---`then` is a Lua keyword, so it is spelled `next`.
-- `next` without capturing: for the library's own bookkeeping reactions
function Future:_next(onFulfilled, onRejected)
  local f = create(self._host)
  self._handled = true
  subscribe(self, function(state, value)
    local handler
    if state == FULFILLED then
      handler = onFulfilled
    else
      handler = onRejected
    end
    if handler == nil then
      if state == FULFILLED then
        resolveWith(f, value)
      else
        rejectWith(f, value)
      end
      return
    end
    local ok, result = pcall(handler, value)
    if ok then
      resolveWith(f, result)
    else
      rejectWith(f, result)
    end
  end)
  return f
end

---`then` is a Lua keyword, so it is spelled `next`. On a host with `capture`
---(extension X1) the handlers run in the execution context captured here.
function Future:next(onFulfilled, onRejected)
  local host = self._host
  local scope = M.capture(host)
  if scope then
    local f, g = onFulfilled, onRejected
    onFulfilled = f and function(value)
      return M.run(host, scope, f, value)
    end
    onRejected = g and function(reason)
      return M.run(host, scope, g, reason)
    end
  end
  return self:_next(onFulfilled, onRejected)
end

function Future:catch(onRejected)
  return self:next(nil, onRejected)
end

function Future:_catch(onRejected)
  return self:_next(nil, onRejected)
end

function Future:finally(onFinally)
  local host = self._host
  return self:next(function(value)
    return Future.resolve(host, onFinally()):_next(function()
      return value
    end)
  end, function(reason)
    return Future.resolve(host, onFinally()):_next(function()
      error(reason, 0)
    end)
  end)
end

-- inspection ------------------------------------------------------------------

function Future:state()
  return self._state == PENDING and "pending" or self._state == FULFILLED and "fulfilled" or "rejected"
end

function Future:host()
  return self._host
end

-- awaiting --------------------------------------------------------------------

---Block the current host task until the future settles. Returns the value, or
---raises the rejection reason. A settled future returns immediately.
function Future:await()
  self._handled = true
  if self._state == PENDING then
    -- a latch the waiting task can wait on: its own host's, when known
    local latch = (taskHosts[coroutine.running()] or self._host).latch()
    subscribe(self, function()
      latch:open()
    end)
    release()
    latch:wait()
  end
  if self._state == REJECTED then
    error(self._value, 0)
  end
  return self._value
end

---Yield the current task until the job queue has run once (the counterpart of
---`await Promise.resolve()`). Works on eager and deferred hosts alike.
function M.tick(host)
  local latch = host.latch()
  enqueueJob(host, function()
    latch:open()
  end)
  release()
  latch:wait()
end

-- combinators -----------------------------------------------------------------

local function toFuture(host, x)
  if isFuture(x) then
    return x
  end
  return Future.resolve(host, x)
end

function Future.all(host, list)
  local n = #list
  local f, resolve, reject = Future.withResolvers(host)
  local results, remaining = {}, n
  if n == 0 then
    resolve(results)
    return f
  end
  for i = 1, n do
    toFuture(host, list[i]):_next(function(v)
      results[i] = v
      remaining = remaining - 1
      if remaining == 0 then
        resolve(results)
      end
    end, reject)
  end
  return f
end

function Future.allSettled(host, list)
  local n = #list
  local f, resolve = Future.withResolvers(host)
  local results, remaining = {}, n
  if n == 0 then
    resolve(results)
    return f
  end
  local function done(i, r)
    results[i] = r
    remaining = remaining - 1
    if remaining == 0 then
      resolve(results)
    end
  end
  for i = 1, n do
    toFuture(host, list[i]):_next(function(v)
      done(i, { status = "fulfilled", value = v })
    end, function(e)
      done(i, { status = "rejected", reason = e })
    end)
  end
  return f
end

-- ambient host ----------------------------------------------------------------

---Spawn `fn` as a host task that knows its host. On a host with `capture` it
---starts in the caller's context (fidelity B2-1: public, so it never reaches
---the host's root context).
function M.spawn(host, fn)
  local real = root(host)
  local spawn = real.capture and function(body)
    real.capture().spawn(body)
  end or real.spawn
  spawn(function()
    taskHosts[coroutine.running()] = host
    fn()
  end)
end

---Associate the running task with `host` (for tasks not spawned by the library).
function M.enter(host)
  taskHosts[coroutine.running()] = host
end

function M.currentHost()
  return taskHosts[coroutine.running()]
end

---@class cordis.AsyncFunction
local AsyncFunction = {}
AsyncFunction.__name = "cordis.AsyncFunction"
M.AsyncFunction = AsyncFunction

function AsyncFunction.is(x)
  return getmetatable(x) == AsyncFunction
end

local function findHost(args)
  for i = 1, args.n do
    local a = args[i]
    if type(a) == "table" then
      local mt = getmetatable(a)
      if mt == Future then
        return a._host
      end
      local finder = type(mt) == "table" and rawget(mt, "__cordis_host")
      if finder then
        return finder(a)
      end
      -- a Context (root, derived, isolated or traced) carries its host
      local Context = package.loaded["cordis.context"]
      if Context and Context.is(a) then
        local host = a.host
        if host then
          return host
        end
      end
    end
  end
end

---Run the async function on `host`; returns a Future of its result.
function AsyncFunction:spawn(host, ...)
  local args = table.pack(...)
  local fn = self.fn
  local f, resolve, reject = Future.withResolvers(host)
  -- extension X1: the body runs in the execution context of the call
  local scope = M.capture(host)
  local spawn = scope
      and function(body)
        scope.spawn(function()
          taskHosts[coroutine.running()] = host
          body()
        end)
      end
    or function(body)
      M.spawn(host, body)
    end
  spawn(function()
    local ok, result = pcall(fn, table.unpack(args, 1, args.n))
    if ok then
      resolve(result)
    else
      reject(result)
    end
  end)
  return f
end

function AsyncFunction:__call(...)
  local args = table.pack(...)
  local host = M.currentHost() or findHost(args)
  if not host then
    error("cordis.async: no host available; call it from a cordis task or pass a Context / Future argument", 2)
  end
  return AsyncFunction.spawn(self, host, ...)
end

---`async function`: returns a callable that, on every call, runs `fn` in a new
---host task and immediately returns a Future of its result. The host is the
---one of the calling task, or found from a Context / Future argument.
function M.async(fn)
  return setmetatable({ fn = fn }, AsyncFunction)
end

---Call `fn` (a plain function, callable table or AsyncFunction) on behalf of
---the library: an AsyncFunction is spawned on `host` directly.
function M.call(host, fn, ...)
  if getmetatable(fn) == AsyncFunction then
    return AsyncFunction.spawn(fn, host, ...)
  end
  return fn(...)
end

---`await x` where `x` may or may not be a Future.
function M.await(x)
  if isFuture(x) then
    return x:await()
  end
  if type(x) == "table" then
    local mt = getmetatable(x)
    local aw = type(mt) == "table" and mt.__await
    if not aw and type(mt) == "table" and mt.__future then
      return mt.__future(x):await()
    end
    if aw then
      return aw(x)
    end
  end
  return x
end

return M
