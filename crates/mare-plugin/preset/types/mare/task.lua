---@meta _
-- LuaLS definitions: cancellation tokens, tasks, channels and clocks (entry: types/mare.lua)

-- ---------------------------------------------------------------------------
-- primitives
-- ---------------------------------------------------------------------------

---@class mare.Token
local Token = {}
function Token:cancel() end
---@return boolean
function Token:is_cancelled() end
---@return mare.Token
function Token:child() end
---@async
function Token:wait() end

---@class mare.Task
local Task = {}
---@async
---@return any ...
function Task:wait() end
function Task:abort() end
---@return boolean
function Task:done() end

--- Tasks, channels, sleeping and clocks. Timers (one-shot and periodic) are `ctx:after(ms, fn)` and
--- `ctx:every(ms, fn)`: they belong to the plugin, so unloading or reloading it cancels them; the
--- returned `mare.Task` cancels one early with `:abort()`, and an error in `fn` is shown in the UI
--- without stopping an `every` timer (return `false` to stop it).
mare.task = {}
---@param fn async fun(...): any
---@return mare.Task
function mare.task.spawn(fn, ...) end
---@async
---@param ms number
---@param cancel? mare.Token
---@return boolean elapsed false when cancelled
function mare.task.sleep(ms, cancel) end
---@return {send: fun(self, v: any): boolean}, {recv: async fun(self): any, try_recv: fun(self): any}
function mare.task.channel() end
---@return mare.Token
function mare.task.token() end
--- Run functions concurrently; returns the index and results of the first to finish.
---@async
---@param ... async fun(): any
---@return integer, any ...
function mare.task.select(...) end
---@async
---@param ms number
---@param fn async fun(...): any
---@return boolean finished, any ...
function mare.task.timeout(ms, fn, ...) end
---@return number epoch ms
function mare.task.now() end
---@return number monotonic ms
function mare.task.clock() end
---@async
function mare.task.yield() end
