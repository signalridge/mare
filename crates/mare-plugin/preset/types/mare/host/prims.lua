---@meta _
-- The kernel capability tables a host plugin receives as `config.prims` from the boot fragment
-- (SPEC 3.0, CK-2 interface §7). Public primitives for host plugins only: never a global, never
-- requirable. `prims.spawn_root` and `prims.capture` are the boot fragment's and the library's and
-- are not listed here. This file: the owner, event, definition and reload tables (mare-fix);
-- `prims.contracts` (mare-api) and `prims.rows` / `prims.refused` (cordis-ext) are typed by
-- their owners.

--- Attribution only (no lifecycle): the fiber that opened an owner closes it.
---@class mare.host.Owners
local Owners = {}
--- A record that attributes listeners, problems, timing and RPC registration ids to plugin `name`.
---@param name string
---@param origin "builtin"|"package"|"user"|"project"|"root"
---@return integer id
function Owners.open(name, origin) end
--- Drop the record and the listeners / local declarations still attributed to it. Idempotent.
---@param id integer
function Owners.close(id) end
--- Record a problem of the owner's plugin (shown in /plugins and mare doctor).
---@param id integer
---@param message string
---@param phase? string
function Owners.problem(id, message, phase) end
--- The owner the running work acts for, or nil for the host.
---@return integer|nil
function Owners.current() end
--- Run `fn(...)` as owner `id`'s work (its emits and logs are attributed to it).
---@async
---@param id integer
---@param fn async fun(...): ...
---@return ...
function Owners.enter(id, fn, ...) end

--- The kernel's event dispatch, used by the transition layer until the event alignment (CK-E).
---@class mare.host.Events
local Events = {}
--- Listen for `owner`; opts as the old `ctx:on` (priority, timeout_ms, slot, once) plus `local`.
---@param owner integer
---@param event string
---@param fn function
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string, once?: boolean, local?: boolean}
---@return fun() unsubscribe
function Events.on(owner, event, fn, opts) end
---@param owner integer
---@param event string
function Events.declare_local(owner, event) end
--- Dispatch in one of the old modes (emit, emit_local, emit_checked[_local], bail[_local], policy,
--- policy_with (options first), rewrite, waterfall[_local], waterfall_checked[_local]; the
--- waterfall forms take the value first). The emitter is `emitter()`, never an argument.
---@async
---@param mode string
---@param event string
---@return ...
function Events.dispatch(mode, event, ...) end
--- The owner id the running work acts for, or "host" (Rust, root).
---@return integer|"host"
function Events.emitter() end
---@param event string
---@param local_only? boolean
---@return boolean
function Events.has_listeners(event, local_only) end
---@return integer
function Events.policy_epoch() end

---@class mare.host.Reload
local Reload = {}
--- Run `fn(...)` holding the reload gate (single flight); raises when one is held.
---@async
---@param fn async fun(...): ...
---@return ...
function Reload.gate(fn, ...) end
--- Wait until no plugin reload is in progress.
---@async
function Reload.barrier() end
---@return integer
function Reload.generation() end

--- `config.prims` as a host plugin receives it (the mare-fix part).
---@class mare.host.Prims
---@field owner mare.host.Owners
---@field events mare.host.Events
---@field reload mare.host.Reload
---@field definition fun(name: string): table|nil the evaluated definition table
---@field module_dir fun(name: string) register the plugin's `lua/` modules for require (idempotent)
