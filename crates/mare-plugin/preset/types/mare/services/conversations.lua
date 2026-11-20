---@meta _
-- LuaLS definitions for the `conversations` service (`ctx.conversations`).

---@class mare.ConversationParentStatus
---@field state "idle"|"working"|"needs_approval"|"needs_input"|"interrupted"|"failed"|"closed"|"finished"
---@field detail? string
---@field actionable? boolean

---@class mare.ConversationInfo
---@field id string
---@field session_id? string
---@field selected boolean
---@field busy boolean
---@field model? string
---@field params? table<string, any>
---@field message_count integer
---@field parent_status? mare.ConversationParentStatus
---@field turn_id? string
---@field ui_context_id? string

---@class mare.ConversationSendResult
---@field text? string
---@field error? string
---@field messages? mare.Message[]
---@field usage? table<string, any>
---@field turn_id? string
---@field side_id? string
---@field queued? boolean

---@class mare.ConversationsService
local ConversationsService = {}

---@param opts? {before_item_id?: string, model?: string, effort?: string}
---@return mare.ConversationInfo|nil info
---@return string? err
function ConversationsService:start(opts) end

---@async
---@param text string
---@param opts? {images?: table[], turn_id?: string}
---@return mare.ConversationSendResult
function ConversationsService:send(text, opts) end

---@return mare.ConversationInfo|nil
function ConversationsService:info() end

---@return boolean|nil ok
---@return string? err
function ConversationsService:close() end

---@return boolean
function ConversationsService:cancel() end

---@return mare.ConversationInfo|nil info
---@return string? err
function ConversationsService:toggle() end
