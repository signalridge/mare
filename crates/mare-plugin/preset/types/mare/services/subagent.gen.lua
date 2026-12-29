---@meta _
-- GENERATED from types/mare/services/contracts/subagent.lua (service `subagent`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SubagentService
local M = {}

--- Request cancellation of a subagent and its descendants.
---@param subagent_id string
---@return table
function M:cancel(subagent_id) end

--- Close admission and wait for the current session's subagents and completion notices.
---@return table
function M:drain() end

--- Get a subagent by its subagent_id (or unique name).
---@param subagent_id string
---@return {ended_at_ms?: integer, error?: {code: string, data?: any, message: string}, error_kind?: string, label?: string, name?: string, parent_session_id?: string, run_id?: string, seq?: integer, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id: string, task?: string, type?: string}
function M:get(subagent_id) end

--- Read a snapshot of a live or finished subagent's transcript (including ephemeral non-persisted children).
---@param subagent_id string
---@return {active_items?: table[], active_turn?: table<string, any>, error?: {code: string, data?: any, message: string}, has_session_file: boolean, live: boolean, messages?: table[], queue?: table<string, any>, seq?: integer, session_epoch?: string, state?: string, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", status_info?: table<string, any>, subagent_id: string}
function M:get_transcript(subagent_id) end

--- List subagents started in this host (optionally paginated by cursor and limit).
---@param opts? {cursor?: string, limit?: integer}
---@return {data: ({ended_at_ms?: integer, error?: {code: string, data?: any, message: string}, error_kind?: string, label?: string, name?: string, parent_session_id?: string, run_id?: string, seq?: integer, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id: string, task?: string, type?: string})[], next_cursor?: string}
function M:list(opts) end

--- List current subagent type definitions in bytewise name order.
---@return {data: {description: string, disallowed_tools?: string[], effort?: string, model?: string, name: string, skills?: string[], system?: string, tools?: string[], when_to_use?: string}[]}
function M:list_types() end

--- Register a session-owned subagent type. Names use ASCII letters, digits, underscore, hyphen or dot; tool and skill lists are dense, nonempty-string arrays without duplicates.
---@param definition {description: string, disallowed_tools?: string[], effort?: string, model?: string, name: string, skills?: string[], system?: string, tools?: string[], when_to_use?: string}
---@param opts? {replace?: boolean}
---@return fun() dispose releases this registration
function M:register_type(definition, opts) end

--- Continue a completed subagent with a follow-up prompt as a new turn.
---@param subagent_id string
---@param prompt string
---@return {ended_at_ms?: integer, error?: {code: string, data?: any, message: string}, error_kind?: string, label?: string, name?: string, parent_session_id?: string, run_id?: string, seq?: integer, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id: string, task?: string, type?: string}
function M:resume(subagent_id, prompt) end

--- Start an isolated child subagent and return its subagent info.
---@param opts mare.SubagentStartParams
---@return {ended_at_ms?: integer, error?: {code: string, data?: any, message: string}, error_kind?: string, label?: string, name?: string, parent_session_id?: string, run_id?: string, seq?: integer, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id: string, task?: string, type?: string}
function M:start(opts) end

--- Deliver steering input to a running subagent.
---@param subagent_id string
---@param text string
---@return table
function M:steer(subagent_id, text) end

--- Wait for a subagent to finish (non-consuming; timeout or cancellation does not cancel the child).
---@param subagent_id string
---@param opts? {timeout_ms?: integer}
---@return {error?: {code: string, data?: any, message: string}, error_kind?: string, final_status?: table<string, any>, messages?: table[], status: "running"|"completed"|"failed"|"cancelled"|"interrupted", stop_reason?: string, subagent_id: string, text?: string, timed_out: boolean, truncated?: boolean, usage?: table}
function M:wait(subagent_id, opts) end
