---@meta _
-- The boot fragment's own capability entries in `config.prims` (SPEC 3.0, CK-1 M11), and the
-- `task` host plugin's service. Public primitives for host plugins only: never a global, never
-- requirable. `prims.spawn_root`, `prims.run_root` and `prims.capture` stay the boot fragment's
-- and are not listed. The owner, event, definition and reload tables: types/mare/host/prims.lua;
-- rows: types/mare/host/loader.lua. Doc: docs/en/extend/host-kernel.md.

--- `config.prims`, the boot fragment's entries.
---@class mare.host.KernelPrims
local KernelPrims = {}

--- Report a plugin callback's error as the kernel does for its own callbacks: a problem line,
--- the log, and a `kernel/error` event (`what` names the callback, e.g. `"cleanup"`).
---@param plugin string
---@param what string
---@param err string
function KernelPrims.handler_failed(plugin, what, err) end

--- Drop plugin `name`'s modules from `package.loaded`; the next `require` reads their files
--- again. The plugin component (mare_kernel/component.lua) calls it when a plugin's fiber unloads.
---@param name string
function KernelPrims.unload_modules(name) end

--- Transitional (CK-2, removed when the plugin-state work lands): mark plugin `name` active with
--- its owner id in the kernel's active set, or inactive with `nil`.
---@param name string
---@param owner integer|nil
function KernelPrims.mark_active(name, owner) end

--- The `task` service (`mare_kernel.plugins.task`): tasks owned by the caller's fiber, aborted
--- when it unloads. Mixed into contexts as `ctx:after`, `ctx:every`, `ctx:spawn`; a plugin reads
--- them through its inject (`inject = { "task" }`).
---@class mare.host.Task
local Task = {}

--- Run `fn` once after `ms` milliseconds.
---@param ms number
---@param fn fun()
---@return mare.Task
function Task:after(ms, fn) end

--- Run `fn` every `ms` milliseconds until it returns false or the fiber unloads.
---@param ms number
---@param fn fun(): boolean|nil
---@return mare.Task
function Task:every(ms, fn) end

--- Start `fn(...)` as a task owned by the caller's fiber.
---@param fn fun(...)
---@return mare.Task
function Task:spawn(fn, ...) end

--- The `kernel` service (`mare_kernel.plugins.kernel`, a contracted mare.Service): the old Ctx
--- introspection and reload methods, one service instead of methods on every ctx.
---@class mare.host.KernelService
local KernelService = {}

--- The plugin rows in definition order.
---@return { name: string, origin: string, active: boolean, overrides: string|nil }[]
function KernelService:plugins() end

--- The current problem lines.
---@return string[]
function KernelService:problems() end

---@param name string
---@return boolean
function KernelService:is_builtin(name) end

--- Plugin `name`'s row (its position in `plugins()`), 0 if it has none. Allowed while working for
--- a peer (the position only, not the rows' origin / active / overrides).
---@param name string
---@return integer
function KernelService:plugin_row(name) end

--- Whether the caller's fiber provides `name`.
---@param name string
---@return boolean
function KernelService:provides(name) end

--- Reload plugin `name`, or every plugin (definitions prepared in Rust, then the tree switches).
---@param name string|nil
---@return string[] applied
function KernelService:reload(name) end

--- Wait until no reload is running.
function KernelService:reload_barrier() end

--- The running (or latest) reload's generation: one more per plugin reload (`/reload`,
--- `/reload <name>`) and per config row update (`/reload config`). Read inside a reload, it names
--- that reload until its `kernel/reloaded`.
---@return integer
function KernelService:reload_generation() end

--- The current event stream session epoch (rotates on session create/resume/fork/switch).
---@return string
function KernelService:session_epoch() end
