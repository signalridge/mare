---@meta _
-- The `conversations` service contract. Part of the built-in contracts (see contracts/schema.lua).
local _ = ...
return {
	["conversations"] = {
		doc = "Ephemeral, parent-isolated side conversations branched from a committed session snapshot.",
		methods = {
			start = {
				doc = "Start a side conversation from a committed snapshot of the current session.",
				expose = "lua",
			},
			send = {
				doc = "Send a question (or queue one in FIFO order) in the open side conversation.",
				expose = "lua",
			},
			info = {
				doc = "Return the open side conversation snapshot, or nil when closed.",
				expose = "lua",
				access = "peer",
				poisoned = "allow",
			},
			close = {
				doc = "Cancel and discard the active side conversation.",
				expose = "lua",
			},
			cancel = {
				doc = "Cancel the active side conversation turn without closing it.",
				expose = "lua",
			},
			toggle = {
				doc = "Toggle focus between the main conversation and an open side conversation.",
				expose = "lua",
			},
		},
	},
}
