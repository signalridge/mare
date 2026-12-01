---@meta _
-- The `options` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean = S.object, S.string, S.boolean
return {
	["options"] = {
		doc = "Host-provided configuration read and transactional update service.",
		errors = {
			reload_failed = {
				doc = "the option batch committed plugin configuration changes, but one or more affected plugins failed to reload afterwards; data = { kind = 'reload_failed', committed = true | string[], plugins = string[], rolled_back? = string[], unconfirmed? = string[] } where committed is true for pure-plugin batches or the sorted committed key list for mixed batches, plugins lists failed-reload plugins, rolled_back (omitted when empty) lists compensated non-plugin keys, and unconfirmed (omitted when empty) lists keys whose rollback/compensation or owner settle confirmation failed (sensitive option values are never included)",
				data = object({
					kind = { type = "string", enum = { "reload_failed" } },
					committed = {
						oneOf = {
							{ type = "boolean", enum = { true } },
							{ type = "array", items = string },
						},
					},
					plugins = { type = "array", items = string },
					rolled_back = { type = "array", items = string },
					unconfirmed = { type = "array", items = string },
				}, { "kind", "committed", "plugins" }),
			},
		},
		methods = {
			get = {
				doc = "Read effective options (or descriptors when opts.describe is true) with live service overrides and shared sensitive-path redaction.",
				expose = "lua",
				async = true,
				poisoned = "allow",
				params = object({
					keys = { type = "array", items = string },
					describe = boolean,
				}),
				order = { "keys", "..." },
				result = { type = "object", additionalProperties = true },
			},
			set = {
				doc = "Validate and transactionally commit a batch of option updates (core options, llm model/effort, and plugins.<plugin>.<option>); pre-commit validation or owner refusal attempts full rollback and raises invalid_arguments (reporting any unconfirmed compensation keys in the message), while post-commit plugin reload failure keeps committed plugin changes, compensates earlier non-plugin writes where possible, and raises options.reload_failed with data = { kind = 'reload_failed', committed = true | string[], plugins = string[], rolled_back? = string[], unconfirmed? = string[] } (committed is true for pure-plugin batches or the committed key list in mixed batches; optional rolled_back and unconfirmed are omitted when empty, with any rollback/compensation or owner settle failures recorded in unconfirmed; sensitive values are omitted).",
				expose = "lua",
				async = true,
				poisoned = "deny",
				params = object({
					values = { type = "object", additionalProperties = true },
					validate_only = boolean,
				}, { "values" }),
				order = { "values", "..." },
				result = object({}),
				errors = { "reload_failed" },
			},
		},
	},
}
