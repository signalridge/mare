---@meta _
-- LuaLS definitions: custom message type registry & append API (entry: types/mare.lua)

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

---@class mare.CustomMessageSpec
---@field validate? fun(msg: mare.CustomMessageInput): boolean?, string?
---@field render? fun(msg: table, opts: {expanded: boolean}): mare.Node
---@field compact? fun(msg: table, opts: {expanded: boolean}): mare.Node
---@field expanded? fun(msg: table, opts: {expanded: boolean}): mare.Node

---@class mare.MessageService
local MessageService = {}

---@param custom_type string
---@param spec mare.CustomMessageSpec|fun(msg: table, opts: {expanded: boolean}): mare.Node
---@return fun() unregister
function MessageService:register_type(custom_type, spec) end

---@param custom_type string
---@return boolean
function MessageService:unregister_type(custom_type) end

---@param custom_type string
---@return mare.CustomMessageSpec?
function MessageService:get_type(custom_type) end

---@return {type: string, has_validate: boolean, has_render: boolean}[]
function MessageService:types() end

---@param msg mare.CustomMessageInput
---@param delivery? mare.CustomMessageDelivery|mare.MessageDeliverAs
---@return {ok: boolean, status: "appended"|"queued"|"deferred"|"triggered", message: table, result?: table}
function MessageService:append(msg, delivery) end
