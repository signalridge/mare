---@meta _
-- Provider plumbing (contract methods with expose = "spi"): built-in providers call these on
-- each other. Not shipped with the public type package (types/): it is not API and may change.

---@class mare.ToolsSpi : mare.ToolsService
local ToolsSpi = {}
---@param call table
---@return boolean
function ToolsSpi:concurrency_safe(call) end
---@return string
function ToolsSpi:cwd() end
---@return integer
function ToolsSpi:generation() end
---@return boolean
function ToolsSpi:has_dynamic_admission() end
function ToolsSpi:invalidate() end
---@param name string
---@return boolean
function ToolsSpi:is_disabled(name) end
---@param path string
---@param data? table
function ToolsSpi:note_read(path, data) end

---@class mare.LlmSpi : mare.LlmService
local LlmSpi = {}
--- Snapshot the observable model/effort state around recoverable session-resume setters; called
--- by the session plugin after publication. Must not mutate state while taking a snapshot.
---@return table
function LlmSpi:restore_snapshot() end
--- `set_model` without the public result and with history restoration flags.
---@async
---@param ref string
---@param opts? {save?: boolean, target?: "session"|"global", restoring?: boolean, checked?: boolean}
---@return mare.Model
function LlmSpi:select_model(ref, opts) end
--- `set_effort` with the history restoration flag `checked`.
---@param effort string
---@param opts? {save?: boolean, target?: "session"|"global", scope_name?: string, also_global?: boolean, checked?: boolean}
function LlmSpi:select_effort(effort, opts) end

---@class mare.SessionSpi : mare.SessionService
local SessionSpi = {}
--- Persist one conversation message synchronously to the session journal; returns the committed
--- record id or `{ status = "read_only", id? }` on a read-only view, and raises an M8 error on failure.
---@async
---@param opts {message: table, id?: string, durable?: boolean, session_id?: string, generation?: string}
---@return string|{status: "read_only", id?: string}
function SessionSpi:persist_message(opts) end
--- Record one tool execution phase (`prepared` | `started` | `completed`); `started` with
--- `call_id` issues the host execution gate acknowledgement after fsync.
---@async
---@param opts {call_id: string, name: string, state: "prepared"|"started"|"completed", side_effect?: string, idempotent?: boolean, durable?: boolean, cancel?: mare.Token, id?: string, session_id?: string, generation?: string}
---@return string|{status: "read_only", id?: string}
function SessionSpi:record_tool_state(opts) end
--- Record an `agent/request` marker synchronously.
---@async
---@param opts {request_id: string, attempt?: integer, durable?: boolean, id?: string, session_id?: string, generation?: string}
---@return string|{status: "read_only", id?: string}
function SessionSpi:record_request(opts) end
--- Record an `agent/request-end` marker synchronously.
---@async
---@param opts {request_id: string, attempt?: integer, durable?: boolean, id?: string, session_id?: string, generation?: string}
---@return string|{status: "read_only", id?: string}
function SessionSpi:record_request_end(opts) end
--- Record an `agent/request-aborted` marker synchronously.
---@async
---@param opts {request_id: string, attempt?: integer, durable?: boolean, id?: string, session_id?: string, generation?: string}
---@return string|{status: "read_only", id?: string}
function SessionSpi:record_request_aborted(opts) end
--- Ensure the parent session header exists before recording sub-agent transcripts.
---@return boolean|nil ok, string? err
function SessionSpi:prepare_children() end
--- Build an authoritative normalized SES-FORK snapshot context without modifying or switching the source session.
---@async
---@param opts? {session_id?: string, before_item_id?: string, model?: string, effort?: string, allow_memory?: boolean}
---@return {session_id: string, leaf_id?: string, messages: mare.Message[], model?: string, effort?: string, name?: string, cwd: string, path?: string, persisted: boolean, source_count: integer}
function SessionSpi:snapshot_context(opts) end

---@class mare.host.RequestLease
local HostRequestLease = {}
--- Give the lease back now (also done when its `<close>` variable goes out of scope, or on GC).
function HostRequestLease:release() end

---@class mare.host.Internal
local HostInternal = {}
--- Notify the host that the active session identity switched (built-in `session` only).
---@param id? string
function HostInternal:set_session_identity(id) end
--- Acquire the request reload gate lease (built-in `agent` only).
---@return mare.host.RequestLease? lease
---@return string? reason
function HostInternal:request_lease() end
--- Read one page of a baseline part for the active RPC caller (built-in `baseline` only).
---@param baseline_id string
---@param part string
---@param cursor? string
---@return table
function HostInternal:baseline_read(baseline_id, part, cursor) end

---@class mare.SessionSpi : mare.SessionService
local SessionSpi = {}
--- Cut a non-yielding in-memory entries snapshot handle (`baseline = true` SPI).
---@return table
function SessionSpi:baseline_cut() end

---@class mare.AgentSpi : mare.AgentService
local AgentSpi = {}
--- Cut a non-yielding active-items/state snapshot handle (`baseline = true` SPI).
---@return table
function AgentSpi:baseline_cut() end
--- Submit prompt or queued input with internal host, UI, and transition options.
---@param input string|table[]
---@param opts? table
---@return table
function AgentSpi:submit(input, opts) end
--- Inject steering input with internal attachment and custom-message options.
---@param input string|table[]
---@param opts? table
---@return table
function AgentSpi:steer_input(input, opts) end
--- Resume an interrupted turn or follow-up queue with internal transition options.
---@param opts? table
---@return table
function AgentSpi:resume(opts) end
--- Update a queued input item with internal image attachment options.
---@param input_id string
---@param opts table
---@return table
function AgentSpi:rewrite_queued(input_id, opts) end
--- Raw lossless conversation messages array for bounded in-process host inspection.
---@return mare.Message[]
function AgentSpi:messages() end
--- Run a policy-bound history query under host cwd policy when outside tool context (built-in `session` only).
---@async
---@param fn function
---@param ... any
---@return any
function HostInternal:run_query(fn, ...) end
--- Stable caller owner identifier for binding pagination cursors under identical policies.
---@return string
function HostInternal:caller_owner() end
--- Multi-host snapshot of `{ session_id, session_epoch? }` entries for `session.list`, or `nil` in single-host mode.
---@return { session_id: string, session_epoch?: string }[]?
function HostInternal:loaded_sessions() end
--- Validate one additional workspace root against physical, protected, and sandbox ceiling rules (built-in `session` only).
---@param path string
---@return string? canonical_path, string? err
function HostInternal:validate_workspace_root(path) end
--- Atomically replace extra workspace directories while keeping `cwd` permanent (built-in `session` only).
---@param dirs string[]
---@return string[]
function HostInternal:replace_workspace_dirs(dirs) end

---@class cordis.Context
---@field host_internal? mare.host.Internal
