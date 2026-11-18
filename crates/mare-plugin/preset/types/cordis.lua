---@meta cordis
-- `require("cordis")`: the plugin framework the plugin tree runs on (cordis-lua, a Lua port of
-- Cordis; vendored in crates/mare-kernel/lua/cordis). Public for plugins in the surface the native
-- plugin conventions use (handoff ck2-interface.md §14): a plugin's ctx (`cordis.Context`),
-- `cordis.class` to write a `mare.Service` subclass, and `cordis.Service`. The host's own entry
-- points (the root context, the host, the loader) are not part of it.

---@class cordis
local cordis = {}

--- A plugin's context: what `apply(ctx, config)` receives. Services are read as fields
--- (`ctx.tools`) once declared in the definition's `inject`.
---@class cordis.Context
---@field logger cordis.LoggerService the plugin's logger (`ctx.logger:warn(...)`, or `ctx.logger(name)`)
---@field policy mare.PolicyService the policy service (`inject = { "policy" }`, §14.12 ④)
---@field bus mare.BusService mare events (`inject = { "bus" }`, §14.12 ①)
local Context = {}

--- An effect of this context's fiber: `execute` runs now and returns its cleanup, which runs when
--- the fiber unloads (or when the returned disposer is called; it is idempotent).
---@param execute fun(): (fun()|nil)
---@param label? string
---@return fun() dispose
function Context:effect(execute, label) end

--- Listen to `name` for this fiber's lifetime; `{ prepend = true }` puts the listener first.
---@param name string
---@param listener function
---@param options? { prepend?: boolean }
---@return fun() dispose
function Context:on(name, listener, options) end

--- `on`, removed after the first call.
---@param name string
---@param listener function
---@return fun() dispose
function Context:once(name, listener) end

--- Call every listener of `name` (Cordis `emit`).
---@param name string
---@param ... any
function Context:emit(name, ...) end

--- Call the listeners of `name` concurrently; settles when all did.
---@param name string
---@param ... any
---@return any future
function Context:parallel(name, ...) end

--- Call the listeners of `name` one after another; settles when all did.
---@param name string
---@param ... any
---@return any future
function Context:serial(name, ...) end

--- The first non-nil value a listener of `name` returns.
---@param name string
---@param ... any
---@return any
function Context:bail(name, ...) end

--- Wrap-around listeners `fn(value, next)` of `name` around `value`.
---@param name string
---@param value any
---@param ... any
---@return any
function Context:waterfall(name, value, ...) end

--- A child fiber that runs `apply(sub)` while every named service is up, and is undone when one
--- goes or is replaced (the way to use an optional service).
---@param names string[]
---@param apply fun(sub: cordis.Context)
---@return any fiber
function Context:inject(names, apply) end

--- The service `name` as this context reads it (traced: a method's `self.ctx` is this context),
--- or nil when it is not up. For a service not declared in `inject` (an optional one, §14).
---@param name string
---@return any|nil
function Context:get(name) end

--- Use a component (a `cordis.class` such as a `mare.Service` subclass, or a definition table) as
--- a child of this context; returns its fiber.
---@param component any
---@param config? any
---@return any fiber
function Context:plugin(component, config) end

---@class cordis.Logger
---@field debug fun(self, ...)
---@field info fun(self, ...)
---@field warn fun(self, ...)
---@field error fun(self, ...)

--- The logger service: a logger named after the plugin (its methods), or one named `name` when
--- called; exported to mare's log.
---@class cordis.LoggerService : cordis.Logger
---@overload fun(name?: string): cordis.Logger

--- A service provided by a fiber: the base class of `mare.Service`.
---@class cordis.Service
---@field ctx cordis.Context the context the current call comes from (the caller, in a method)
cordis.Service = {}

--- Create a class `name` deriving from `parent`; instances are made with `Class.new(...)` or used
--- as components with `ctx:plugin(Class)`. `Class.super` is the parent class.
---@param name string
---@param parent? table
---@return table
function cordis.class(name, parent) end

return cordis
