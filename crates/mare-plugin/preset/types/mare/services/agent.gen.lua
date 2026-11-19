---@meta _
-- GENERATED from types/mare/services/contracts/agent.lua (service `agent`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.AgentService
local M = {}

--- List messages currently in the agent model context for the open session.
---@return {data: table<string, any>[], next_cursor?: string}
function M:list_messages() end

--- Clear both steer and follow-up queues without cancelling the running turn.
---@return {cancelled: ({content?: table[], delivery: "steer"|"follow_up", id: string, images: {mime: string, path?: string, size?: integer}[], text: string})[]}
function M:queue_clear() end

--- Queued inputs in delivery order (steer items first, then follow-ups; image metadata only, unpaged as queues are small).
---@return {data: ({content?: table[], delivery: "steer"|"follow_up", id: string, images: {mime: string, path?: string, size?: integer}[], text: string})[], next_cursor?: string}
function M:queue_list() end

--- Remove one queued input by id and return its item metadata.
---@param id string
---@return {content?: table[], delivery: "steer"|"follow_up", id: string, images: {mime: string, path?: string, size?: integer}[], text: string}
function M:queue_remove(id) end
