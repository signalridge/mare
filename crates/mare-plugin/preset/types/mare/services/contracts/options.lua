---@meta _
-- The `options` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean = S.object, S.string, S.boolean
return {
	["options"] = {
		doc = "Host-provided configuration read and transactional update service.",
		errors = {
			reload_failed = {
				doc = "the option batch committed configuration changes, but one or more affected plugins failed to reload afterwards; data = { kind = 'reload_failed', committed = true, plugins = string[] } where plugins lists failed-reload plugins (sensitive option values are never included)",
				data = object({
					kind = { type = "string", enum = { "reload_failed" } },
					committed = { type = "boolean", enum = { true } },
					plugins = { type = "array", items = string },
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
				doc = "Validate, apply, and publish a batch of option updates (core options, llm model/effort, and plugins.<plugin>.<option>); validation errors raise invalid_arguments without applying, apply failures report the error and unapplied keys without rolling back prior applied options, and post-commit plugin reload failure raises options.reload_failed with data = { kind = 'reload_failed', committed = true, plugins = string[] } (sensitive values are omitted).",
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
