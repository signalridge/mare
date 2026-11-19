---@meta _
-- Built-in event-only contract roots (`policy` decision points and `rewrite` points, SPEC §5.8.3).
local _ = ...

local policy_base_props = {
	decision = { type = "string", enum = { "allow", "deny", "ask" } },
	reason = { type = "string" },
	category = { type = "string" },
	categories = { type = "array", items = { type = "string" } },
	grant = { type = "string", enum = { "allow", "allow_session", "allow_amend" } },
	abort = { type = "boolean" },
	unavailable = { type = "boolean" },
	human_approval = { type = "string" },
	amendment = { type = "object" },
	sandbox = {},
	sandbox_constraints = { type = "array" },
}

local function merge(extra)
	local out = {}
	for k, v in pairs(policy_base_props) do
		out[k] = v
	end
	for k, v in pairs(extra or {}) do
		out[k] = v
	end
	return { type = "object", properties = out, required = { "decision" }, additionalProperties = false }
end

local approval_result = merge({
	permissions = { type = "object" },
	permission_constraints = { type = "array", items = { type = "object" } },
	scope = { type = "string", enum = { "turn", "session" } },
	source = { type = "string" },
})

local before_result = merge({
	sandbox_grant = {},
})

return {
	["tool"] = {
		owner = "tools",
		doc = "Tool execution policy and rewrite points.",
		events = {
			["before"] = {
				doc = "Policy gate evaluated on frozen tool call arguments before execution.",
				mode = "policy",
				expose = "lua",
				result = before_result,
			},
			["approval"] = {
				doc = "Tri-state tool approval decision point.",
				mode = "policy",
				expose = "lua",
				result = approval_result,
			},
			["approval-host"] = {
				doc = "Host-level tri-state tool approval decision point.",
				mode = "policy",
				expose = "lua",
				result = approval_result,
			},
			["rewrite"] = {
				doc = "Strict sequential rewrite chain run on tool arguments before freezing for policy.",
				mode = "rewrite",
				expose = "lua",
			},
		},
	},
	["net"] = {
		owner = "permissions",
		doc = "Network access approval policy points.",
		events = {
			["approval"] = {
				doc = "Affirmative network access approval point.",
				mode = "policy",
				expose = "lua",
				affirmative = true,
			},
			["approval-host"] = {
				doc = "Host-level affirmative network access approval point.",
				mode = "policy",
				expose = "lua",
				affirmative = true,
			},
		},
	},
	["permission"] = {
		owner = "permissions",
		doc = "Permission verdict tightening policy point.",
		events = {
			["verdict"] = {
				doc = "Secondary policy check that may tighten a tool/before verdict and joins ask reasons.",
				mode = "policy",
				expose = "lua",
				join_ask_reasons = true,
			},
		},
	},
	["fs"] = {
		owner = "tools",
		doc = "Filesystem edit/write intent policy points.",
		events = {
			["edit-intent"] = {
				doc = "Policy gate evaluated before editing an existing workspace file.",
				mode = "policy",
				expose = "lua",
			},
			["write-intent"] = {
				doc = "Policy gate evaluated before writing a workspace file.",
				mode = "policy",
				expose = "lua",
			},
		},
	},
	["request"] = {
		owner = "agent",
		doc = "Model request readiness policy point.",
		events = {
			["ready"] = {
				doc = "Policy gate evaluated before dispatching an LLM provider request.",
				mode = "policy",
				expose = "lua",
			},
		},
	},
}
