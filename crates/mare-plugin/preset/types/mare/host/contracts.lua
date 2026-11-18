---@meta _
-- LuaLS types for the contracts primitives (SPEC 3.2.2 part three; ck2-interface.md §10). Host
-- plugins get them as `config.prims.contracts`; they are never a global or a module, so plugins
-- reach contracts only through `mare.Service` / `ctx:provide` and `mare.contracts`.

--- What `admit` admitted, for one `export`.
---@class mare.host.ContractHandle

---@class mare.host.Contracts
local Contracts = {}

--- mare.Service's class table, handed once by service.lua: admission's walk over a provider's class
--- chain stops at it, by identity.
---@param class table
function Contracts.base(class) end

--- Contract selection and admission for the running owner (`prims.owner.current()`): the declared
--- contract, or the runtime one in `options.contract`, never replaced by a different one; the value
--- implements every required method, optional ones are functions or absent, a full contract
--- declares every function the value has, and an `authorizes` performer is overridden with its
--- public method. Nothing is registered. Raises when refused (the provide fails).
---@param name string
---@param value any
---@param options? {contract?: table, unconfined?: boolean}
---@return mare.host.ContractHandle
function Contracts.admit(name, value, options) end

--- The methods the contract declares for Lua callers (lua, spi, both; not remote-only), before `export`.
---@param handle mare.host.ContractHandle
---@return string[]
function Contracts.methods(handle) end

--- One method's guard, for `mare.Service`'s per-method wrappers (ck2-interface.md §11); nil for a
--- name-only contract or an undeclared method. `enter(...)` checks the caller's grant and the
--- arguments, `leave(packed)` settles and checks the result (typed methods), `fail(err)` turns a
--- raised value into the structured error. A registration's disposer is returned as it is.
---@param handle mare.host.ContractHandle
---@param method string
---@return mare.host.MethodGuard?
function Contracts.method_guard(handle, method) end

---@class mare.host.MethodGuard
---@field typed boolean
---@field registration boolean
---@field enter fun(...): table? an error value, or nil to proceed
---@field leave fun(packed: table): any, table? the value, or nil and an error value
---@field fail fun(err: any): table the error value a caller catches

--- The contract's `registration = true` methods (before `export`).
---@param handle mare.host.ContractHandle
---@return string[]
function Contracts.registrations(handle) end

--- Whether the contract is a full one: its value is reached through the guards. A name-only
--- contract has none and its value is provided as it is.
---@param handle mare.host.ContractHandle
---@return boolean
function Contracts.full(handle) end

--- The methods the admitted contract exposes to remote callers only (`expose = "remote"`): not Lua
--- API, a Lua caller is refused.
---@param handle mare.host.ContractHandle
---@return string[]
function Contracts.remote_methods(handle) end

--- Take the running JSON export's permit for `service.method`: true once, for the export's own
--- target (what a remote-only method answers to); false for a Lua caller or a nested call.
---@param service string
---@param method string
---@return boolean
function Contracts.take_export(service, method) end

--- The active owner of plugin row `plugin` (nil when it is not running): a native caller's
--- identity, resolved from the plugin its fiber belongs to.
---@param plugin string?
---@return integer?
function Contracts.owner_of(plugin) end

--- Register what `handle` admitted: the JSON export, the catalog, `permitted` / `validate`. Once
--- per handle.
---@param handle mare.host.ContractHandle
---@param value any
---@return integer seq the registration
function Contracts.export(handle, value) end

--- The guarded view of registration `seq`: undeclared keys refused before the value is read,
--- arguments and results checked, errors structured; refused (`unavailable`) once withdrawn.
---@param name string
---@param value table
---@param seq integer
---@return table
function Contracts.view(name, value, seq) end

--- Remove registration `seq` of `owner` at once (idempotent, synchronous: it runs in effect
--- cleanups). In-flight JSON calls end `unavailable`.
---@param owner integer
---@param seq integer
---@return boolean removed
function Contracts.withdraw(owner, seq) end

--- Whether work done now (a peer's grant included) may call `service.method`.
---@param service string
---@param method string
---@return boolean
function Contracts.permitted(service, method) end

--- Check `value` against `service.method`'s result contract without calling anything.
---@param service string
---@param method string
---@param value any
---@return true
function Contracts.validate(service, method, value) end

--- Public (were `ctx:permitted` / `ctx:validate`): the same two checks, for any plugin. Installed by the
--- `contracts` host plugin (tree mode).
---@class mare.contracts
mare.contracts = {}

--- Whether work done now (a peer's grant included) may call `service.method`.
---@param service string
---@param method string
---@return boolean
function mare.contracts.permitted(service, method) end

--- Check `value` against `service.method`'s result contract without calling anything.
---@param service string
---@param method string
---@param value any
---@return true ok raises `invalid_result: ...` otherwise
function mare.contracts.validate(service, method, value) end
