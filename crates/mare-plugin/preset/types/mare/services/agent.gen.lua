---@meta _
-- GENERATED from types/mare/services/contracts/agent.lua (service `agent`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.AgentService
local M = {}

--- Cancel or halt the active turn (optionally checking `turn_id` and/or clearing queued inputs) and return any removed queued items.
---@param opts? {clear_queue?: boolean, mode?: "cancel"|"halt", reason?: string, request_id?: string, turn_id?: string}
---@return {duplicate?: boolean, removed: ({content?: table[], images: {data?: string, mime: string, path?: string, size?: integer}[], input_id: string, lane: "steer"|"follow_up", text: string})[], turn_id?: string}
function M:cancel(opts) end

--- Resume an interrupted turn or run queued inputs (`steer` and `follow_up`).
---@param opts? {effort?: string, expected_session?: {session_epoch: string, session_id: string}, output_schema?: table, source?: string, system?: string, tools?: (string|table)[]}
---@return {turn_id: string}
function M:continue(opts) end

--- Remove one queued input item by `input_id`.
---@param input_id string
---@return table
function M:delete_queued(input_id) end

--- Snapshot of current agent activity (`busy`, `turn_id`, `queued` count, `model`, `effort`, `activity`).
---@return {activity?: {extra: table, extra_errors: table}, busy: boolean, effort?: string, interrupted?: boolean, message_count?: integer, model?: string, queued: integer, session_id?: string, turn_cancelled?: boolean, turn_id?: string}
function M:get() end

--- Current conversation messages visible to the model (optionally paginated by cursor and limit).
---@param opts? {cursor?: string, limit?: integer}
---@return {data: table[], next_cursor?: string}
function M:list_messages(opts) end

--- Queued inputs in delivery order (steer items first, then follow-ups; image metadata only).
---@return {data: ({content?: table[], images: {data?: string, mime: string, path?: string, size?: integer}[], input_id: string, lane: "steer"|"follow_up", text: string})[]}
function M:list_queue() end

--- Submit user input to the agent (queued inputs enter follow_up by default, or steer via `agent.steer`); starts a turn when idle, or handles busy state via `when_busy` (`queue` default, or `reject`).
---@param input string|({data?: string, duration_secs?: number, mime?: string, name?: string, path?: string, text?: string, transcription?: string, type: "text"|"image"|"file"|"audio"|"video"})[]
---@param opts? {effort?: string, expected_session?: {session_epoch: string, session_id: string}, output_schema?: table, request_id?: string, source?: string, system?: string, tools?: (string|table)[], when_busy?: "queue"|"reject"}
---@return {duplicate?: boolean, input_id?: string, status: "started"|"queued", turn_id?: string}
function M:prompt(input, opts) end

--- Inject steering input into the currently running turn.
---@param input string|({data?: string, duration_secs?: number, mime?: string, name?: string, path?: string, text?: string, transcription?: string, type: "text"|"image"|"file"|"audio"|"video"})[]
---@param opts? {expected_turn_id?: string, request_id?: string, source?: string}
---@return {duplicate?: boolean, input_id: string}
function M:steer(input, opts) end

--- Update the content and/or lane of one queued input item.
---@param input_id string
---@param opts? {input?: string|({data?: string, duration_secs?: number, mime?: string, name?: string, path?: string, text?: string, transcription?: string, type: "text"|"image"|"file"|"audio"|"video"})[], lane?: "steer"|"follow_up"}
---@return {content?: table[], images: {data?: string, mime: string, path?: string, size?: integer}[], input_id: string, lane: "steer"|"follow_up", text: string}
function M:update_queued(input_id, opts) end

--- Block until the specified (or active) turn settles and return its `Turn` snapshot.
---@param turn_id? string
---@param opts? {timeout_ms?: integer}
---@return {completed_at?: integer, error?: string, error_kind?: string, messages?: table[], not_sent?: boolean, save_warning?: string, started_at: integer, status: "completed"|"cancelled"|"failed"|"running", structured?: any, termination_reason?: string, text?: string, timed_out?: boolean, turn_id: string, usage?: table}
function M:wait(turn_id, opts) end
