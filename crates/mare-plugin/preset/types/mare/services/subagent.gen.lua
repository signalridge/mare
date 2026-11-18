---@meta _
-- GENERATED from types/mare/services/contracts/subagent.lua (service `subagent`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SubagentService
local M = {}

--- Request cancellation of a subagent and its descendants.
---@param session_id string
---@return {cancelled: boolean}
function M:cancel(session_id) end

--- Get a subagent by its child session_id (or unique name).
---@param session_id string
---@return mare.SubagentInfo
function M:get(session_id) end

--- List subagents spawned in this host (optionally paginated by cursor and limit).
---@param opts? {cursor?: string, limit?: integer}
---@return {data: mare.SubagentInfo[], next_cursor?: string}
function M:list(opts) end

--- Spawn an isolated child subagent and return its subagent info.
---@param opts {config?: table, cwd?: string, effort?: string, label?: string, messages?: table[], model?: string, name?: string, output_schema?: table, params?: table, persona?: string, phase?: string, prompt: string, run_id?: string, sections?: table[], seq?: integer, system?: string, task?: string, tools?: string[]}
---@return mare.SubagentInfo
function M:spawn(opts) end

--- Deliver steering input to a running subagent.
---@param session_id string
---@param text string
---@return {delivered: boolean}
function M:steer(session_id, text) end

--- Wait for a subagent to finish (non-consuming; timeout or cancellation does not cancel the child).
---@param session_id string
---@param opts? {timeout_ms?: integer}
---@return mare.SubagentWaitResult
function M:wait(session_id, opts) end
