---@meta _
-- The `options` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean = S.object, S.string, S.boolean
return {
	["options"] = {
		doc = "Host-provided configuration read and transactional update service.",
		errors = {
			reload_failed = {
				doc = "the option batch committed plugin configuration changes, but one or more affected plugins failed to reload afterwards (committed plugin changes are kept; any earlier core/model/effort/manager writes in a mixed batch are rolled back, and any unconfirmed or rollback-failed keys are reported in `unconfirmed`)",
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
				poisoned = "allow",
				params = object({
					keys = { type = "array", items = string },
					describe = boolean,
				}),
				order = { "keys", "..." },
				result = { type = "object", additionalProperties = true },
			},
			set = {
				doc = "Validate and transactionally commit a batch of option updates (core options, llm model/effort, and plugins.<plugin>.<option>); pre-commit validation or owner refusal rolls back all changes, while post-commit plugin reload failure keeps the committed plugin changes and raises options.reload_failed (rolling back earlier non-plugin writes in mixed batches).",
				expose = "lua",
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
