---@meta _
-- LuaLS definitions: sub-agents and the codemode sandbox VM (entry: types/mare.lua)

---@class mare.agent
mare.agent = {}
--- Run an independent agent loop in a new VM + thread.
--- Root config `agents.max_active` (default 16) bounds all live descendant threads, including
--- startup/shutdown; `agents.max_depth` (default 4) bounds edges from the root (zero disables
--- children). Descendants cannot override these limits. Admission errors contain
--- `agent_capacity_limit`, `agent_depth_limit`, or `agent_tree_closed`.
--- cancel() cancels this child and its descendants. Host shutdown closes admission and waits
--- for all descendant cleanup; cancellation is cooperative, not forced OS-thread termination.
--- The sub-agent's prompt (SPEC §5.5, its VM's agent layer): `persona` replaces the identity
--- (interpolated), `sections` adds or shadows sections ({name, order, text, tag?, raw?,
--- interpolate?, complete?}, text a string) for this sub-agent only, `system` is the whole prompt
--- (verbatim). `params` are the sub-agent's model-parameter selections (its agent layer, above
--- its config and below its own session): on the parent's current model it starts with the
--- parent session's values, `effort` = `params.effort`, `params` wins. The parent's parameter
--- rules (`mare.params{}`, `mare.model{ params = }`) reach it with their Lua functions.
--- In a saved, writable parent session, the host creates and writes a child transcript and assigns
--- its identity. This is a message transcript, not a recoverable tool-state journal: child
--- mode retains its no durable-start/ack gate and no crash-recovery semantics.
--- `run_id` and `seq` are optional grouping metadata, not binding credentials.
--- An ephemeral or read-only parent does not record a child transcript. A direct tool call
--- against an as-yet-unsaved writable parent fails; an ordinary agent turn saves the parent
--- before it starts its tools.
---@param opts {prompt: string, name?: string, run_id?: string, seq?: integer, label?: string, phase?: string, task?: string, model?: string, effort?: string, params?: table<string, any>, system?: string, persona?: string, sections?: table[], cwd?: string, tools?: string[], messages?: table[], config?: table, output_schema?: table}
---@return {id: fun(self): string, next_event: async fun(self): {name: string, payload: any}|nil, wait: async fun(self): {text: string, structured?: any, messages: table[], usage: table, error?: string, error_kind?: string}, cancel: fun(self), steer: fun(self, text: string): boolean}
function mare.agent.spawn(opts) end
---@class mare.AgentInfo
---@field id string
---@field numericId integer
---@field name? string
---@field label? string
---@field runId? string
---@field seq? integer
---@field task? string
---@field parentSession? string
---@field parentGeneration? string
---@field childSessionId? string
---@field status "running"|"completed"|"failed"|"cancelled"
---@field startedAtMs integer
---@field endedAtMs? integer
---@field error? string

---@class mare.AgentWaitResult
---@field id string
---@field status "running"|"completed"|"failed"|"cancelled"
---@field timedOut boolean
---@field text? string
---@field messages? table[]
---@field usage? table
---@field error? string

--- List all subagents spawned in this host.
---@return mare.AgentInfo[]
function mare.agent.list() end
--- Get a subagent by id ("agent-1"), numeric id ("1"), name, or child_session_id.
---@param id string
---@return mare.AgentInfo|nil
function mare.agent.get(id) end
--- Wait for a subagent to finish (non-consuming; timeout/cancel does not cancel the child).
---@async
---@param id string
---@param opts? {timeout_ms?: integer, cancel?: mare.Token}
---@return mare.AgentWaitResult
function mare.agent.wait(id, opts) end
--- Steer a running subagent.
---@param id string
---@param text string
---@return boolean
function mare.agent.steer(id, text) end
--- Cancel a subagent by id or name.
---@param id string
---@return boolean
function mare.agent.cancel(id) end
--- A host-owned binding, if the child has a transcript. For display association only.
---@param id integer
---@return {child_session_id: string, parent_session: string, parent_generation: string}|nil
function mare.agent.identity(id) end
--- What of a config value would not reach a sub-agent's VM: "<function site>: <reason>" for each
--- function inside it that can't be carried (it captures a userdata, a thread or a built-in the
--- globals don't reach). `mare doctor` uses it for the parameter rules.
---@param value any
---@return string[]
function mare.agent.uncarried(value) end
--- The sub-agent rule the parent's approval dialog showed and the user chose to remember, once,
--- by the `rule_token` of its `tool/approval-result` (the permissions plugin persists it).
---@param token integer
---@return table|nil rule
function mare.agent.take_rule(token) end
--- In a sub-agent sharing its parent's permission configuration (the tools service calls it):
--- lift the inherited ceiling for this allowed call when the parent's rules allow it too.
---@async
---@param call table the frozen call (id, approval_key, name, arguments, cwd)
---@param info table
---@return boolean lifted
function mare.agent.rule_lift(call, info) end
--- Apply host-owned scoped grants to a frozen call's ceiling. No caller-supplied grant is trusted.
---@param call table
---@return boolean lifted
function mare.agent.permission_lift(call) end
--- Commit the intersection of a pending host approval and the effective permissions.
--- No matching pending approval means no grant; turn/session lifetime remains host-owned.
---@param call table
---@param permissions mare.PermissionProfile
---@param scope? "turn"|"session"
function mare.agent.permission_commit(call, permissions, scope) end

---@class mare.Sandbox
local Sandbox = {}
---@async
---@param code string
---@return {result: any, output: string}|nil result
---@return string|nil err
function Sandbox:run(code) end

---@class mare.sandbox
mare.sandbox = {}
--- Whitelist VM for codemode: only table/string/math/utf8/coroutine + exposed functions.
---@param opts? {expose?: table<string, any>, timeout_ms?: number}
---@return mare.Sandbox
function mare.sandbox.new(opts) end
