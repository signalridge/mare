---@meta _
-- GENERATED from types/mare/services/contracts/jobs.lua (service `jobs`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.JobsService
local M = {}

--- Mark a job as backgrounded so completion emits a notification.
---@param job_id string
---@return table
function M:background(job_id) end

--- Request a running job to stop (SIGTERM, then SIGKILL after kill_grace_ms).
---@param job_id string
---@param reason? string
---@param opts? {silent?: boolean}
---@return table
function M:cancel(job_id, reason, opts) end

--- Background jobs in start order, optionally filtered by owner (with optional cursor pagination).
---@param opts? {cursor?: string, limit?: integer, owner?: string}
---@return {data: ({background?: boolean, description?: string, ended_at_ms?: integer, exit_code?: integer, exit_signal?: integer, job_id: string, kill_reason?: string, kill_requested?: boolean, kind: string, label?: string, over_limit?: integer, owner: string, started_at_ms: integer, status: "running"|"completed"|"failed"|"cancelled"|"interrupted", stop_unconfirmed?: boolean, [string]: any})[], next_cursor?: string}
function M:list(opts) end

--- Non-consumingly read job output starting at byte `offset`, with a trailing [status: ...] line.
---@param job_id string
---@param opts? {max_bytes?: integer, offset?: integer}
---@return {done?: boolean, dropped?: integer, next_offset?: integer, text: string}
function M:read(job_id, opts) end
