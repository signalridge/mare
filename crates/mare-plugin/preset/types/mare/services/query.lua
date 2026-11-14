---@meta _
-- Public query contract, independent of the registry implementation or any source provider.

---@class mare.QueryService
local QueryService = {}
--- Register capability operations owned by this caller; removed automatically on disposal.
--- In-process callbacks execute in a narrowed strict read-only/deny-all-network lifetime.
--- Missing/opaque source capabilities are not locally enforceable and cannot execute.
--- Underlying primitives enforce
--- the frozen policy. Do not use host/background callbacks as a source of read authority.
---@param name string
---@param def {priority?: integer, source?: {capability: "in-process"|"opaque"}, operations: table<string, fun(args: table, opts?: {cancel?: mare.Token, provider?: string}): table>}
---@return fun() unregister idempotent; also runs on owner disposal and cancels active calls
function QueryService:register(name, def) end
---@return {name: string, generation: string, priority: integer, source: {capability: string}, operations: string[]}[]
function QueryService:providers() end
---@param operation string
---@return boolean
function QueryService:supports(operation) end
--- Requires an execution context (tool or policy-bound RPC). Fails closed when provider
--- disappears; does not retry another provider. Cursors are bound to registration generation.
---@async
---@param operation string
---@param args table
---@param opts? {cancel?: mare.Token, provider?: string}
---@return table result includes provider and opaque cursor when paged
function QueryService:call(operation, args, opts) end
