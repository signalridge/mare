---@meta _
-- LuaLS definitions: custom message type types and Lua-only `get_type` (entry: types/mare.lua).

---@alias mare.MessageDeliverAs "steer"|"follow_up"|"next_turn"

---@class mare.CustomMessageDelivery
---@field trigger_turn? boolean
---@field deliver_as? mare.MessageDeliverAs
---@field wait? boolean

---@class mare.CustomMessageInput
---@field type string
---@field content string|table[]
---@field display? boolean
---@field details? any
---@field timestamp? number
---@field delivery? mare.CustomMessageDelivery
---@field request_id? string

---@class mare.CustomMessageSpec
---@field validate? fun(msg: mare.CustomMessageInput): boolean?, string?
---@field render? fun(msg: table, opts: {expanded: boolean}): mare.Node?
---@field compact? fun(msg: table, opts: {expanded: boolean}): mare.Node?
---@field expanded? fun(msg: table, opts: {expanded: boolean}): mare.Node?

---@class mare.MessageService
local MessageService = {}

--- Look up the normalized active spec for a registered custom message type.
---@param custom_type string
---@return mare.CustomMessageSpec?
function MessageService:get_type(custom_type) end
