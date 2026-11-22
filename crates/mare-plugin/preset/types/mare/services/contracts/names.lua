---@meta _
-- Name-only contracts of the domains that have not migrated to full contracts yet. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer = S.object, S.string, S.integer
local open_object = { type = "object", additionalProperties = true }
return {
	["approvals"] = {
		essential = true,
		required = {
			"policy",
			"set",
			"revision",
			"version",
			"gate",
			"request",
			"register_reviewer",
			"admit",
			"inheritance",
			"review_required",
			"delegation_services",
		},
		optional = {},
	},
	["changes"] = {
		required = { "turns", "diffs", "rewind" },
		optional = {},
		events = {
			["rewound"] = {
				doc = "Workspace file changes were rewound to an earlier turn.",
				mode = "emit",
				expose = "lua",
				data = object({
					turn = integer,
					restored = { type = "array", items = string },
					conflicts = { type = "array", items = string },
					missing = { type = "array", items = string },
					refused = { type = "array", items = string },
					failed = { type = "array", items = open_object },
				}, { "turn" }, true),
			},
		},
	},
	["copy"] = {
		required = { "last", "text", "write", "response", "blocks", "align_tables" },
		optional = {},
		events = {
			["request"] = {
				doc = "Request the copy service to copy text to the clipboard or output.",
				mode = "emit",
				expose = "lua",
				data = object({ text = string, kind = string, from = string }, { "text" }, true),
			},
		},
	},
	["images"] = { required = { "show" }, optional = {} },
	["permissions"] = {
		essential = true,
		required = {
			"preset",
			"set",
			"presets",
			"rules",
			"check",
			"rule_verdict",
			"describe",
			"add_rules",
			"request",
			"grants",
			"describe_request",
			"resolve_request",
			"commit_request",
			"policy_revision",
			"is_partial",
		},
		optional = {},
	},
	["review"] = {
		required = { "run", "viewer" },
		optional = {},
		events = {
			["completed"] = {
				doc = "Automated code review run completed.",
				mode = "emit",
				expose = "lua",
				data = object({
					target = open_object,
					hint = string,
					text = string,
					error = string,
				}, { "text" }, true),
			},
		},
	},
	["update-check"] = {
		required = { "check" },
		optional = {},
		events = {
			["available"] = {
				doc = "A newer release version was found by update-check.",
				mode = "emit",
				expose = "lua",
				data = open_object,
			},
		},
	},
}
