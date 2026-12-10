---@meta _
-- GENERATED from types/mare/services/contracts/tasks.lua (service `tasks`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.TasksService
local M = {}

--- Return the currently active child approval descriptor for this session, or nil (Lua-only).
---@return {subagent_id?: string, label: string, request_id?: any}|nil
function M:active_approval() end

--- Return sanitized task snapshots for all tracked tasks in insertion order (Lua-only).
---@return table[]
function M:all() end

--- List queued child approval origin descriptors belonging to this session (Lua-only).
---@return table[]
function M:approval_queue() end

--- Return a sanitized task snapshot for `subagent_id`, or nil (Lua-only).
---@param subagent_id string
---@return table|nil
function M:by_subagent(subagent_id) end

--- Close the active task/subagent view back to its parent (Lua-only).
---@return boolean
function M:close_view() end

--- Count active subagents, waiting tasks, and the active running workflow (Lua-only).
---@return integer
---@return integer
---@return table|nil
function M:counts() end

--- Return metadata about the currently open task/subagent transcript view, or nil (Lua-only).
---@return table|nil
function M:current_view() end

--- Return whether the below-editor tasks dock currently has keyboard focus (Lua-only).
---@return boolean
function M:dock_focused() end

--- Transition a task to a terminal status idempotently.
---@param task_id string
---@param status "running"|"completed"|"failed"|"cancelled"|"interrupted"
---@param opts? {ended_at_ms?: integer, error?: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, summary?: string, tokens?: integer, tool_count?: integer, [string]: any}
---@return {description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string}
function M:finish(task_id, status, opts) end

--- Get a task by task_id in the current session.
---@param task_id string
---@return {description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string}
function M:get(task_id) end

--- Return whether `subagent_id` has a live workflow parent task (Lua-only).
---@param subagent_id string
---@return boolean
function M:has_workflow_parent(subagent_id) end

--- List tasks in the current session.
---@param opts? {include_finished?: boolean, kind?: "subagent"|"workflow", parent_id?: string}
---@return {data: ({description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string})[]}
function M:list(opts) end

--- Subscribe to task store redraw notifications and return a disposer (Lua-only).
---@param cb fun()
---@return fun() dispose releases this registration
function M:on_redraw(cb) end

--- Open the transcript/inspection view for `subagent_id` (Lua-only).
---@param subagent_id string
---@param opts? {from_agents?: boolean, [string]: any}
---@return boolean
function M:open_subagent(subagent_id, opts) end

--- Open the transcript/inspection view for `task_id` (Lua-only).
---@param task_id string
---@param opts? {from_agents?: boolean, [string]: any}
---@return boolean
function M:open_task(task_id, opts) end

--- Register a task owned by the caller; finalized or detached when its effect is disposed.
---@param opts {description?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, started_at_ms?: integer, subagent_id?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, callbacks?: table, cancel?: fun(task_id: string), open?: fun(task_id: string), steer?: (fun(task_id: string, text: string, opts?: {client_id?: string}): table|boolean|nil), [string]: any}
---@return fun() dispose releases this registration
function M:register(opts) end

--- Synchronize active and queued approval state from a late-attaching UI tracker (Lua-only).
---@param asking? table
---@param pending? table[]
---@param request_id? any
---@return nil
function M:sync_approvals(asking, pending, request_id) end

--- Update mutable fields or live progress on an active task.
---@param opts {description?: string, label?: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, phase?: string, status?: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string, [string]: any}
---@return {description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string}
function M:update(opts) end
