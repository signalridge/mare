-- Future: the Lua counterpart of a JS Promise.
--
-- A Future is bound to a `cordis.Host`. Reactions (`next` / `catch` / `finally`)
-- never run synchronously inside `resolve` / `reject`: they are queued on a
-- per-host job queue that is drained by a host task, like JS microtasks.
-- `await` blocks the current host task; it must be called inside a task.
local proto = require("cordis.proto")
local symbols = require("cordis.symbols")

local M = {}

local PENDING, FULFILLED, REJECTED = 0, 1, 2

local CLOSE_MT = {
  __close = function(guard)
    guard[1]()
  end,
}

-- Wait-graph tracking for deadlock / re-entrant cycle detection across
-- derived Futures, late adoption, combinators, and spawned async tasks.
local awaitingFuture = setmetatable({}, { __mode = "k" })
local awaitLatch = setmetatable({}, { __mode = "k" })
local awaitCycleErr = setmetatable({}, { __mode = "k" })
local blockedCount = 0

local function hasRejectedAllInput(node, seen)
  if type(node) ~= "table" then
    return false
  end
  if node._state == REJECTED or node._hasRejected then
    return true
  end
  if not node._isAll or seen[node] then
    return false
  end
  seen[node] = true
  local dep = node._waitDep
  if dep and hasRejectedAllInput(dep, seen) then
    return true
  end
  local deps = node._waitDeps
  if deps then
    for d in pairs(deps) do
      if hasRejectedAllInput(d, seen) then
        return true
      end
    end
  end
  return false
end

local function findCycleError(node, targetCo, visited, activeErr)
  if type(node) == "thread" then
    if node == targetCo then
      return activeErr or true
    end
    if visited[node] then
      return nil
    end
    visited[node] = true
    local nextFut = awaitingFuture[node]
    if nextFut then
      return findCycleError(nextFut, targetCo, visited, activeErr)
    end
    return nil
  end
  if type(node) ~= "table" or node._state ~= PENDING or visited[node] then
    return nil
  end
  if node._isAll and hasRejectedAllInput(node, {}) then
    return nil
  end
  visited[node] = true
  local err = node._waitCycleErr or activeErr
  local dep = node._waitDep
  if dep then
    local found = findCycleError(dep, targetCo, visited, err)
    if found then
      return found
    end
  end
  local deps = node._waitDeps
  if deps then
    for dep in pairs(deps) do
      local found = findCycleError(dep, targetCo, visited, err)
      if found then
        return found
      end
    end
  end
  return nil
end

local function tryDrainDeps(node, co, visited)
  if type(node) ~= "table" or node._state ~= PENDING or visited[node] then
    return false
  end
  visited[node] = true
  local drain = node._drainOnAwait
  if drain and drain(co) then
    return true
  end
  local dep = node._waitDep
  if dep and tryDrainDeps(dep, co, visited) then
    return true
  end
  local deps = node._waitDeps
  if deps then
    for d in pairs(deps) do
      if tryDrainDeps(d, co, visited) then
        return true
      end
    end
  end
  return false
end

local function collectReachableWaiters(node, visited, outWaiters)
  if type(node) == "thread" then
    if visited[node] then
      return
    end
    visited[node] = true
    if awaitingFuture[node] ~= nil then
      outWaiters[#outWaiters + 1] = node
      if #outWaiters >= blockedCount then
        return
      end
      collectReachableWaiters(awaitingFuture[node], visited, outWaiters)
    end
    return
  end
  if type(node) ~= "table" or node._state ~= PENDING or visited[node] then
    return
  end
  if node._isAll and hasRejectedAllInput(node, {}) then
    return
  end
  visited[node] = true
  local dep = node._waitDep
  if dep then
    collectReachableWaiters(dep, visited, outWaiters)
    if #outWaiters >= blockedCount then
      return
    end
  end
  local deps = node._waitDeps
  if deps then
    for d in pairs(deps) do
      collectReachableWaiters(d, visited, outWaiters)
      if #outWaiters >= blockedCount then
        return
      end
    end
  end
end

local function incInCount(target)
  if type(target) ~= "thread" then
    target._inCount = (target._inCount or 0) + 1
  end
end

local function decInCount(target)
  if type(target) ~= "thread" then
    local c = target._inCount
    if c and c > 1 then
      target._inCount = c - 1
    else
      target._inCount = nil
    end
  end
end

local cycleWatcherCount = 0

local function watchCycle(fut, cb)
  if type(fut) == "table" and fut._state == PENDING and not fut._onWaitCycle then
    fut._onWaitCycle = cb
    cycleWatcherCount = cycleWatcherCount + 1
  end
end

local function unwatchCycle(fut)
  if type(fut) == "table" and fut._onWaitCycle then
    fut._onWaitCycle = nil
    cycleWatcherCount = cycleWatcherCount - 1
  end
end

local function dependsOn(node, target, seen)
  if rawequal(node, target) then
    return true
  end
  if type(node) ~= "table" or node._state ~= PENDING then
    return false
  end
  seen = seen or {}
  if seen[node] then
    return false
  end
  seen[node] = true
  local dep = node._waitDep
  if dep and dependsOn(dep, target, seen) then
    return true
  end
  local deps = node._waitDeps
  if deps then
    for d in pairs(deps) do
      if dependsOn(d, target, seen) then
        return true
      end
    end
  end
  return false
end

M.watchCycle = watchCycle
M.unwatchCycle = unwatchCycle
M.dependsOn = dependsOn

-- States: 0 = exploring on stack, 1 = dead, 2 = reaches `node` uncovered, 3 = reaches `node` covered
local function findWatchCycles(cur, node, state, watchers, seenWatchers)
  if rawequal(cur, node) then
    return 2
  end
  if type(cur) ~= "table" or cur._state ~= PENDING then
    return 1
  end
  local st = state[cur]
  if st ~= nil then
    return st == 0 and 1 or st
  end
  state[cur] = 0
  local reach = 1
  local dep = cur._waitDep
  if dep then
    local r = findWatchCycles(dep, node, state, watchers, seenWatchers)
    if r == 2 or (r == 3 and reach == 1) then
      reach = r
    end
  end
  local deps = cur._waitDeps
  if deps then
    for d in pairs(deps) do
      local r = findWatchCycles(d, node, state, watchers, seenWatchers)
      if r == 2 or (r == 3 and reach == 1) then
        reach = r
      end
    end
  end
  if reach == 2 and cur._onWaitCycle then
    if not seenWatchers[cur] then
      seenWatchers[cur] = true
      watchers[#watchers + 1] = cur
    end
    reach = 3
  end
  state[cur] = reach
  return reach
end

local function addWaitDep(node, target, cycleErr)
  if node == nil or target == nil or node._state ~= PENDING then
    return
  end
  if type(target) ~= "thread" and target._state ~= PENDING then
    return
  end
  if cycleErr ~= nil then
    node._waitCycleErr = cycleErr
  end
  local deps = node._waitDeps
  if deps then
    if deps[target] then
      return
    end
    deps[target] = true
  elseif node._waitDep == nil then
    node._waitDep = target
  elseif node._waitDep == target then
    return
  else
    deps = { [node._waitDep] = true, [target] = true }
    node._waitDep = nil
    node._waitDeps = deps
  end
  incInCount(target)
  if
    cycleWatcherCount > 0
    and type(node) ~= "thread"
    and (node._inCount or 0) > 0
    and type(target) == "table"
    and target._state == PENDING
  then
    local watchers, seenWatchers = {}, {}
    local res = findWatchCycles(target, node, {}, watchers, seenWatchers)
    if res == 2 and node._onWaitCycle and not seenWatchers[node] then
      seenWatchers[node] = true
      watchers[#watchers + 1] = node
    end
    for i = 1, #watchers do
      local w = watchers[i]
      local cb = w._onWaitCycle
      if cb then
        unwatchCycle(w)
        cb()
      end
    end
  end
  if blockedCount > 0 and (type(node) == "thread" or (node._inCount or 0) > 0) then
    local canReach = false
    if type(target) == "thread" then
      canReach = awaitingFuture[target] ~= nil
    elseif target._waitDep ~= nil or target._waitDeps ~= nil then
      canReach = true
    end
    if canReach then
      local outWaiters = {}
      collectReachableWaiters(target, {}, outWaiters)
      for i = 1, #outWaiters do
        local waiterCo = outWaiters[i]
        if awaitCycleErr[waiterCo] == nil then
          local awaitedFut = awaitingFuture[waiterCo]
          if awaitedFut then
            while awaitedFut._state == PENDING and tryDrainDeps(awaitedFut, waiterCo, {}) do
            end
            if awaitedFut._state == PENDING and findCycleError(awaitedFut, waiterCo, {}) then
              awaitCycleErr[waiterCo] = true
              local latch = awaitLatch[waiterCo]
              if latch then
                latch:open()
              end
            end
          end
        end
      end
    end
  end
end

local function removeWaitDep(node, target)
  if node == nil or target == nil then
    return
  end
  local removed = false
  if node._waitDep == target then
    node._waitDep = nil
    removed = true
  elseif node._waitDeps and node._waitDeps[target] then
    node._waitDeps[target] = nil
    removed = true
  end
  if removed then
    decInCount(target)
  end
end

M.addWaitDep = addWaitDep
M.removeWaitDep = removeWaitDep

local waitGuardPool = {}
local WAIT_DEP_GUARD_MT = {
  __close = function(guard)
    local f, co = guard[1], guard[2]
    guard[1], guard[2] = nil, nil
    removeWaitDep(f, co)
    if #waitGuardPool < 32 then
      waitGuardPool[#waitGuardPool + 1] = guard
    end
  end,
}

local function acquireWaitGuard(f, co)
  addWaitDep(f, co)
  local n = #waitGuardPool
  local guard
  if n > 0 then
    guard = waitGuardPool[n]
    waitGuardPool[n] = nil
  else
    guard = setmetatable({}, WAIT_DEP_GUARD_MT)
  end
  guard[1], guard[2] = f, co
  return guard
end

---@class cordis.Future
local Future = {}
Future.__index = Future
Future.__name = "cordis.Future"
M.Future = Future

local function isFuture(x)
  return type(x) == "table" and rawequal(getmetatable(x), Future)
end
Future.is = isFuture
M.isFuture = isFuture

-- per-host job queue ---------------------------------------------------------

local queues = setmetatable({}, { __mode = "k" })

-- the host a context or a Future exposes is a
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
  assert(type(host) == "table" and host.spawn and host.latch, "Future requires a cordis.Host")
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
    local h = q.head
    while h <= q.tail do
      local j, argc = q[h], q[h + 1]
      local ok, err
      if argc == 7 then
        local a, b, c, d, e, g, k = q[h + 2], q[h + 3], q[h + 4], q[h + 5], q[h + 6], q[h + 7], q[h + 8]
        q[h], q[h + 1], q[h + 2], q[h + 3], q[h + 4], q[h + 5], q[h + 6], q[h + 7], q[h + 8] =
          nil, nil, nil, nil, nil, nil, nil, nil, nil
        h = h + 9
        q.head = h
        ok, err = pcall(j, a, b, c, d, e, g, k)
      elseif argc == 3 then
        local a, b, c = q[h + 2], q[h + 3], q[h + 4]
        q[h], q[h + 1], q[h + 2], q[h + 3], q[h + 4] = nil, nil, nil, nil, nil
        h = h + 5
        q.head = h
        ok, err = pcall(j, a, b, c)
      elseif argc == 1 then
        local a = q[h + 2]
        q[h], q[h + 1], q[h + 2] = nil, nil, nil
        h = h + 3
        q.head = h
        ok, err = pcall(j, a)
      else
        q[h], q[h + 1] = nil, nil
        h = h + 2
        q.head = h
        ok, err = pcall(j)
      end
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
    q.head, q.tail = 1, 0
    drainers[me] = nil
    q.drainer = nil
    q.scheduled = false
  end)
end

local function ensureQueue(host)
  local key = root(host)
  local q = queues[key]
  if not q then
    q = { head = 1, tail = 0, scheduled = false, host = key }
    queues[key] = q
  end
  return key, q
end

local function enqueue0(host, job)
  local key, q = ensureQueue(host)
  local t = q.tail
  q[t + 1], q[t + 2] = job, 0
  q.tail = t + 2
  if not q.scheduled then
    startDrainer(key, q)
  end
end

local function enqueue1(host, job, a)
  local key, q = ensureQueue(host)
  local t = q.tail
  q[t + 1], q[t + 2], q[t + 3] = job, 1, a
  q.tail = t + 3
  if not q.scheduled then
    startDrainer(key, q)
  end
end

local function enqueue3(host, job, a, b, c)
  local key, q = ensureQueue(host)
  local t = q.tail
  q[t + 1], q[t + 2], q[t + 3], q[t + 4], q[t + 5] = job, 3, a, b, c
  q.tail = t + 5
  if not q.scheduled then
    startDrainer(key, q)
  end
end

local function enqueue7(host, job, a, b, c, d, e, g, k)
  local key, q = ensureQueue(host)
  local t = q.tail
  q[t + 1], q[t + 2], q[t + 3], q[t + 4], q[t + 5], q[t + 6], q[t + 7], q[t + 8], q[t + 9] = job, 7, a, b, c, d, e, g, k
  q.tail = t + 9
  if not q.scheduled then
    startDrainer(key, q)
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
function M.queueMicrotask(host, job)
  enqueue0(host, job)
end

-- execution contexts -------------------------------------------

---The execution context of the running code, if the host has `capture`:
---`host.capture() -> scope`, where `scope.run(fn, ...)` calls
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
  return scope.run(M.call, host, fn, ...)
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

-- the rejection reason of a cancelled task's Future
M.CANCELLED = setmetatable({}, {
  __tostring = function()
    return "cordis: task cancelled"
  end,
})

local function startTask(host, scope, callFn, fn, ...)
  local args = table.pack(...)
  local f, resolve, reject = Future.withResolvers(host)
  local started, done = false, false
  local taskCo
  local handle = scope.spawn(function()
    started = true
    taskCo = coroutine.running()
    taskHosts[taskCo] = host
    local ok, result
    do
      local _ <close> = acquireWaitGuard(f, taskCo)
      ok, result = pcall(callFn, host, fn, table.unpack(args, 1, args.n))
    end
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
        if not started or done or coroutine.running() == taskCo then
          return false
        end
        if handle.cancel() == false then
          return false
        end
        reject(M.CANCELLED)
        return true
      end
  end
  return f
end

---Start a user callback as its own task in `scope` and return a Future of its
---result (with `scope` nil: call it inline, as `M.call`). When the
---scope's `spawn` returns a handle with `cancel`, a second value is returned, a
---function that cancels the task if it has started and not finished, and then
---rejects the Future with `M.CANCELLED`.
function M.start(host, scope, fn, ...)
  if scope == nil then
    local res = M.call(host, fn, ...)
    return res
  end
  return startTask(host, scope, M.call, fn, ...)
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

local ADOPT = {}
local WAITER = {}

local function openLatch(latch)
  latch:open()
end

local runNextReaction
local settle

local function dispatchReaction(host, parent, r1, r2, r3, r4, state, value)
  if rawequal(r2, WAITER) then
    enqueue1(host, openLatch, r1)
  elseif rawequal(r2, ADOPT) then
    enqueue3(host, settle, r1, state, value)
  else
    enqueue7(host, runNextReaction, r1, parent, r2, r3, r4, state, value)
  end
end

function settle(self, state, value)
  if self._state ~= PENDING then
    return
  end
  self._state = state
  self._value = value
  local dep = self._waitDep
  if dep then
    self._waitDep = nil
    decInCount(dep)
  end
  local deps = self._waitDeps
  if deps then
    self._waitDeps = nil
    for d in pairs(deps) do
      decInCount(d)
    end
  end
  self._waitCycleErr = nil
  self._drainOnAwait = nil
  unwatchCycle(self)
  if self._r1 ~= nil then
    local r1, r2, r3, r4 = self._r1, self._r2, self._r3, self._r4
    self._r1, self._r2, self._r3, self._r4 = nil, nil, nil, nil
    dispatchReaction(self._host, self, r1, r2, r3, r4, state, value)
  elseif self._reactions then
    local reactions = self._reactions
    self._reactions = nil
    for i = 1, reactions.n, 4 do
      local r1 = reactions[i]
      if r1 ~= nil then
        dispatchReaction(self._host, self, r1, reactions[i + 1], reactions[i + 2], reactions[i + 3], state, value)
      end
    end
  end
end

local function subscribe(self, r1, r2, r3, r4)
  if self._state == PENDING then
    local reactions = self._reactions
    if reactions then
      local n = reactions.n
      reactions[n + 1] = r1
      reactions[n + 2] = r2
      reactions[n + 3] = r3
      reactions[n + 4] = r4
      reactions.n = n + 4
      reactions.live = reactions.live + 1
    elseif self._r1 ~= nil then
      self._reactions = { self._r1, self._r2, self._r3, self._r4, r1, r2, r3, r4, n = 8, live = 2 }
      self._r1, self._r2, self._r3, self._r4 = nil, nil, nil, nil
    else
      self._r1, self._r2, self._r3, self._r4 = r1, r2, r3, r4
    end
  else
    dispatchReaction(self._host, self, r1, r2, r3, r4, self._state, self._value)
  end
end

local function resolveWith(self, value)
  if self._state ~= PENDING or self._locked then
    return
  end
  if rawequal(value, self) then
    return settle(self, REJECTED, "cannot resolve a future with itself")
  end
  if isFuture(value) then
    self._locked = true
    self._handled = true
    value._handled = true
    if value._state == PENDING then
      addWaitDep(self, value)
      subscribe(value, self, ADOPT)
    else
      enqueue3(value._host, settle, self, value._state, value._value)
    end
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
    if rawequal(fut, self) then
      return settle(self, REJECTED, "cannot resolve a future with itself")
    end
    fut._handled = true
    if fut._state == PENDING then
      addWaitDep(self, fut)
      subscribe(fut, self, ADOPT)
    else
      enqueue3(fut._host, settle, self, fut._state, fut._value)
    end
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
  if not realHosts[host] then
    assert(type(host) == "table" and host.spawn and host.latch, "Future requires a cordis.Host")
  end
  return setmetatable({ _host = host, _state = PENDING }, Future)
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
  if type(value) ~= "table" then
    if not realHosts[host] then
      assert(type(host) == "table" and host.spawn and host.latch, "Future requires a cordis.Host")
    end
    return setmetatable({ _host = host, _state = FULFILLED, _value = value }, Future)
  end
  if rawequal(getmetatable(value), Future) then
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

local function asCallable(fn)
  if fn == nil or symbols.isSymbol(fn) then
    return nil
  end
  return proto._resolveCallable(fn)
end

local PASSTHROUGH = {}
local function resolveAndInvoke(handler, value)
  local fn = asCallable(handler)
  if fn == nil then
    return PASSTHROUGH
  end
  return fn(value)
end

function runNextReaction(f, parent, onFulfilled, onRejected, scope, state, value)
  if parent then
    removeWaitDep(f, parent)
  end
  local handler
  if state == FULFILLED then
    handler = onFulfilled
  else
    handler = onRejected
  end
  if handler == nil then
    settle(f, state, value)
    return
  end
  local runnerCo = coroutine.running()
  local isFn = type(handler) == "function"
  local spawned = not isFn and scope ~= nil and drainers[runnerCo] ~= nil
  local ok, result
  do
    local _ <close> = acquireWaitGuard(f, runnerCo)
    if isFn then
      if scope then
        ok, result = pcall(M.run, f._host, scope, handler, value)
      else
        ok, result = pcall(handler, value)
      end
    elseif scope then
      ok, result = pcall(M.run, f._host, scope, resolveAndInvoke, handler, value)
    else
      ok, result = pcall(resolveAndInvoke, handler, value)
    end
  end
  if not ok then
    rejectWith(f, result)
  elseif not isFn then
    if spawned and isFuture(result) then
      addWaitDep(f, result)
      result:_next(function(v)
        removeWaitDep(f, result)
        if rawequal(v, PASSTHROUGH) then
          settle(f, state, value)
        else
          settle(f, FULFILLED, v)
        end
      end, function(err)
        removeWaitDep(f, result)
        rejectWith(f, err)
      end)
    elseif rawequal(result, PASSTHROUGH) then
      settle(f, state, value)
    else
      resolveWith(f, result)
    end
  else
    resolveWith(f, result)
  end
end

---`then` is a Lua keyword, so it is spelled `next`.
-- `next` without capturing: for the library's own bookkeeping reactions
function Future:_next(onFulfilled, onRejected)
  local f = create(self._host)
  self._handled = true
  if self._state == PENDING then
    addWaitDep(f, self)
    subscribe(self, f, onFulfilled, onRejected)
  else
    enqueue7(self._host, runNextReaction, f, nil, onFulfilled, onRejected, nil, self._state, self._value)
  end
  return f
end

---`then` is a Lua keyword, so it is spelled `next`. On a host with `capture`
---the handlers run in the execution context captured here.
function Future:next(onFulfilled, onRejected)
  local host = self._host
  local scope = M.capture(host)
  local f = create(host)
  self._handled = true
  if self._state == PENDING then
    addWaitDep(f, self)
    subscribe(self, f, onFulfilled, onRejected, scope)
  else
    enqueue7(host, runNextReaction, f, nil, onFulfilled, onRejected, scope, self._state, self._value)
  end
  return f
end

function Future:catch(onRejected)
  return self:next(nil, onRejected)
end

function Future:_catch(onRejected)
  return self:_next(nil, onRejected)
end

function Future:finally(onFinally)
  if onFinally == nil then
    return self:next(nil, nil)
  end
  local host = self._host
  local out = create(host)
  addWaitDep(out, self)
  local p = self:next(function(value)
    removeWaitDep(out, self)
    local fn = asCallable(onFinally)
    if fn == nil then
      settle(out, FULFILLED, value)
      return
    end
    local runnerCo = coroutine.running()
    local res
    do
      local _ <close> = acquireWaitGuard(out, runnerCo)
      res = Future.resolve(host, fn())
    end
    addWaitDep(out, res)
    return res:_next(function()
      settle(out, FULFILLED, value)
    end, function(err)
      settle(out, REJECTED, err)
    end)
  end, function(reason)
    removeWaitDep(out, self)
    local fn = asCallable(onFinally)
    if fn == nil then
      settle(out, REJECTED, reason)
      return
    end
    local runnerCo = coroutine.running()
    local res
    do
      local _ <close> = acquireWaitGuard(out, runnerCo)
      res = Future.resolve(host, fn())
    end
    addWaitDep(out, res)
    return res:_next(function()
      settle(out, REJECTED, reason)
    end, function(err)
      settle(out, REJECTED, err)
    end)
  end)
  addWaitDep(out, p)
  p:_catch(function(err)
    settle(out, REJECTED, err)
  end)
  return out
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
    local co = coroutine.running()
    while self._state == PENDING do
      while self._state == PENDING and tryDrainDeps(self, co, {}) do
      end
      if self._state ~= PENDING then
        break
      end
      local cycleErr = findCycleError(self, co, {})
      if cycleErr then
        error(
          type(cycleErr) == "table" and cycleErr
            or require("cordis.error").Error.new("cannot await a re-entrant isolate update while notifying"),
          0
        )
      end
      do
        -- a latch the waiting task can wait on: its own host's, when known
        local latch = (taskHosts[co] or self._host).latch()
        subscribe(self, latch, WAITER)
        awaitingFuture[co] = self
        awaitLatch[co] = latch
        blockedCount = blockedCount + 1
        incInCount(self)
        local _ <close> = setmetatable({
          function()
            if awaitingFuture[co] == self then
              awaitingFuture[co] = nil
              awaitLatch[co] = nil
              blockedCount = blockedCount - 1
              decInCount(self)
            end
            awaitCycleErr[co] = nil
            if self._state == PENDING then
              if rawequal(self._r1, latch) and rawequal(self._r2, WAITER) then
                self._r1, self._r2, self._r3, self._r4 = nil, nil, nil, nil
              elseif self._reactions then
                local reactions = self._reactions
                for i = reactions.n - 3, 1, -4 do
                  if rawequal(reactions[i], latch) and rawequal(reactions[i + 1], WAITER) then
                    reactions[i], reactions[i + 1], reactions[i + 2], reactions[i + 3] = nil, nil, nil, nil
                    local live = reactions.live - 1
                    reactions.live = live
                    if live == 0 then
                      self._reactions = nil
                    else
                      local n = reactions.n
                      while n > 0 and reactions[n - 3] == nil do
                        n = n - 4
                      end
                      reactions.n = n
                      if n > 8 and live * 8 <= n then
                        local compact = { live = live }
                        local w = 0
                        for j = 1, n, 4 do
                          local r1 = reactions[j]
                          if r1 ~= nil then
                            compact[w + 1] = r1
                            compact[w + 2] = reactions[j + 1]
                            compact[w + 3] = reactions[j + 2]
                            compact[w + 4] = reactions[j + 3]
                            w = w + 4
                          end
                        end
                        compact.n = w
                        self._reactions = compact
                      end
                    end
                    break
                  end
                end
              end
            end
          end,
        }, CLOSE_MT)
        release()
        latch:wait()
      end
    end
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
  enqueue1(host, openLatch, latch)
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
  f._isAll = true
  local results, remaining = {}, n
  if n == 0 then
    resolve(results)
    return f
  end
  local hasRejected = false
  local pendingFuts
  for i = 1, n do
    local fut = toFuture(host, list[i])
    if fut._state == REJECTED or fut._hasRejected then
      hasRejected = true
      f._hasRejected = true
      results = nil
    elseif not hasRejected and fut._state == PENDING then
      pendingFuts = pendingFuts or {}
      pendingFuts[#pendingFuts + 1] = fut
    end
    fut:_next(function(v)
      removeWaitDep(f, fut)
      if not results then
        return
      end
      results[i] = v
      remaining = remaining - 1
      if remaining == 0 then
        local out = results
        results = nil
        resolve(out)
      end
    end, function(err)
      removeWaitDep(f, fut)
      results = nil
      reject(err)
    end)
  end
  if not hasRejected and pendingFuts then
    for i = 1, #pendingFuts do
      addWaitDep(f, pendingFuts[i])
    end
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
      local out = results
      results = nil
      resolve(out)
    end
  end
  for i = 1, n do
    local fut = toFuture(host, list[i])
    addWaitDep(f, fut)
    fut:_next(function(v)
      removeWaitDep(f, fut)
      done(i, { status = "fulfilled", value = v })
    end, function(e)
      removeWaitDep(f, fut)
      done(i, { status = "rejected", reason = e })
    end)
  end
  return f
end

-- ambient host ----------------------------------------------------------------

---Spawn `fn` as a host task that knows its host. On a host with `capture` it
---starts in the caller's context through the public host facade, never in
---the host's root context.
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
  return rawequal(getmetatable(x), AsyncFunction)
end

local function findHost(args)
  for i = 1, args.n do
    local a = args[i]
    if type(a) == "table" then
      local mt = getmetatable(a)
      if rawequal(mt, Future) then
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

local function invokePlain(_, fn, ...)
  return fn(...)
end

---Run the async function on `host`; returns a Future of its result (and an
---optional cancellation function when spawned in a cancellable `scope`).
function AsyncFunction:spawn(host, ...)
  -- the body runs in the execution context of the call
  local scope = M.capture(host)
  if scope then
    return startTask(host, scope, invokePlain, self.fn, ...)
  end
  local args = table.pack(...)
  local fn = self.fn
  local f, resolve, reject = Future.withResolvers(host)
  M.spawn(host, function()
    local childCo = coroutine.running()
    local ok, result
    do
      local _ <close> = acquireWaitGuard(f, childCo)
      ok, result = pcall(fn, table.unpack(args, 1, args.n))
    end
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
  local f = AsyncFunction.spawn(self, host, ...)
  return f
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
  if rawequal(getmetatable(fn), AsyncFunction) then
    local f = AsyncFunction.spawn(fn, host, ...)
    return f
  end
  return fn(...)
end

---Like `M.call`, also returning the cancellation handle when `fn` is an
---`AsyncFunction` spawned in a cancellable execution scope.
function M.callCancellable(host, fn, ...)
  if rawequal(getmetatable(fn), AsyncFunction) then
    return AsyncFunction.spawn(fn, host, ...)
  end
  local res = fn(...)
  return res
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
