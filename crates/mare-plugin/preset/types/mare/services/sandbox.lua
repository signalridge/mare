---@meta _
--- Sandbox service definitions (`ctx.sandbox`: `mare.SandboxService`).

--- Configuration for mare.plugin("sandbox", options); raw VM limits are forwarded unchanged.
---@class mare.SandboxServiceConfig: mare.SandboxOptions
---@field max_message_bytes? integer 0 inherits max_bytes (default)
---@field max_output_bytes? integer 0 inherits max_bytes (default)
---@field execution_mode? "per-call"|"persistent-in-memory"|"vm-script"
---@field script_persistence? boolean
---@field max_sub_calls_per_minute? integer
---@field max_parallel_sub_calls? integer

---@class mare.SandboxRunOptions
---@field capabilities? string[] explicit registered tool names (default none)
---@field timeout_ms? integer|false RPC null corresponds to explicit no elapsed deadline
---@field state_owner? string owner-scoped retained environment ID
---@field yield_time_ms? integer
---@field max_output_tokens? integer
---@field id? string unique active run identifier (max 256 bytes)
---@field cancel? mare.Token lifetime of execution, independent of start/wait request
---@field wait_cancel? mare.Token cancels only initial start wait; an interrupted unhanded cell is stopped

---@class mare.SandboxRunResult
---@field id? string
---@field result? any lossless JSON return value
---@field output string emitted text
---@field output_items? table[] ordered text/image/audio blocks
---@field error? string
---@field is_error boolean
---@field cancelled boolean
---@field stop_unconfirmed? boolean

---@class mare.SandboxCellResult
---@field cell_id string
---@field status "running"|"completed"|"failed"|"terminated"|"missing"
---@field content table[] only newly emitted blocks since the previous start/wait
---@field result? any
---@field error? string
---@field cancelled boolean
---@field is_error boolean
---@field stop_unconfirmed? boolean

---@class mare.SandboxService
local Service = {}
--- Discover tools currently callable through controlled scripts; includes MCP codemode tier.
---@async
---@return {name:string,description:string,parameters:table}[]
function Service:catalog() end
--- Run through an independently authorized/persisted outer tool call. RPC sandbox.run maps here.
---@async
---@param code string
---@param opts? mare.SandboxRunOptions
---@return mare.SandboxRunResult
function Service:run(code, opts) end
--- Execute inside an existing tool context; every nested call remains independently guarded.
---@async
---@param code string
---@param opts mare.SandboxRunOptions
---@param tctx mare.ToolContext
---@return mare.ToolResult details contains SandboxRunResult
function Service:execute(code, opts, tctx) end
---@param id string
---@return boolean active
function Service:cancel(id) end
--- Cancel active scripts and clear session-local JSON memory after confirmed cleanup.
---@async
---@return {ok:boolean,stop_unconfirmed?:boolean}
function Service:reset() end
---@return {running:integer,stored_keys:integer,retains_state:boolean,store_durable:boolean}
function Service:status() end
---@param code string
---@param opts? mare.SandboxRunOptions
---@return mare.SandboxCellResult
function Service:start(code, opts) end
---@async
---@param id string
---@param opts? {yield_time_ms?:integer,max_output_tokens?:integer,terminate?:boolean,cancel?:mare.Token}
---@return mare.SandboxCellResult
function Service:wait(id, opts) end
---@return {id:string,status:string}[] only this caller's cells
function Service:list() end
