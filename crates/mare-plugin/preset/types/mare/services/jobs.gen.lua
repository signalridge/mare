---@meta _
-- GENERATED from types/mare/services/contracts/jobs.lua (service `jobs`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.JobsService
local M = {}

--- Mark a job as backgrounded so completion emits a notification.
---@param id string
---@return table
function M:background(id) end

--- Request a running job to stop (SIGTERM, then SIGKILL after kill_grace_ms).
---@param id string
---@param reason? string
---@param opts? {silent?: boolean}
---@return {killed: boolean}
function M:kill(id, reason, opts) end

--- Background jobs in start order, optionally filtered by owner.
---@param owner? string
---@return {data: ({background?: boolean, code?: integer, description?: string, ended?: integer, id: string, kill_reason?: string, kill_requested?: boolean, kind: string, label?: string, over_limit?: integer, owner: string, signal?: integer, started: integer, status: "running"|"completed"|"failed"|"killed"|"interrupted", stop_unconfirmed?: boolean, [string]: any})[], next_cursor?: string}
function M:list(owner) end

--- Read new output from a job since the last read (consumes it), with a trailing [status: ...] line.
---@param id string
---@param opts? {max_bytes?: integer}
---@return {done?: boolean, dropped?: integer, text: string}
function M:read(id, opts) end
