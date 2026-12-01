---@meta _
-- GENERATED from types/mare/services/contracts/tasks.lua (service `tasks`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.TasksService
local M = {}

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

--- List tasks in the current session.
---@param opts? {include_finished?: boolean, kind?: "subagent"|"workflow", parent_id?: string}
---@return {data: ({description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string})[]}
function M:list(opts) end

--- Register a task owned by the caller; finalized or detached when its effect is disposed.
---@param opts {description?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, started_at_ms?: integer, subagent_id?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, callbacks?: table, cancel?: fun(task_id: string), open?: fun(task_id: string), steer?: (fun(task_id: string, text: string, opts?: {client_id?: string}): table|boolean|nil), [string]: any}
---@return fun() dispose releases this registration
function M:register(opts) end

--- Update mutable fields or live progress on an active task.
---@param opts {description?: string, label?: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, phase?: string, status?: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string, [string]: any}
---@return {description?: string, ended_at_ms?: integer, error?: string, kind: "subagent"|"workflow", label: string, last_action?: string, meta?: table<string, any>, metrics?: table<string, any>, parent_id?: string, phase?: string, run_id?: string, seq?: integer, session_id?: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", subagent_id?: string, summary?: string, task_id: string, tokens?: integer, tool_count?: integer, type?: string, waiting?: boolean, waiting_reason?: string}
function M:update(opts) end
