---@meta _
-- The `hooks` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer, boolean = S.object, S.string, S.integer, S.boolean
local hook_mode = {
	type = "string",
	enum = { "emit", "parallel", "serial", "waterfall", "policy" },
}
return {
	["hooks"] = {
		doc = "Subscribe to Cordis bus events and policy decision points from plugins or RPC clients.",
		methods = {
			subscribe = {
				doc = "Subscribe `handle(event, mode, args)` to a bus event or policy decision point. "
					.. "Returns a registration removed on release or client disconnect.",
				expose = "both",
				access = "peer",
				params = object({
					event = string,
					priority = integer,
					prepend = boolean,
					timeout_ms = integer,
				}, { "event" }),
				order = { "event", "..." },
				registration = true,
				callbacks = {
					handle = {
						type = "fun(event: string, mode: string, args: any[]): any",
						params = object({
							event = string,
							mode = hook_mode,
							args = { type = "array" },
						}, { "event", "mode", "args" }),
						order = { "event", "mode", "args" },
					},
				},
			},
		},
	},
}
