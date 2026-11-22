---@meta _
-- The `tools` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, integer, string, boolean = S.object, S.integer, S.string, S.boolean

local tool_result_block = {
	oneOf = {
		object({ type = { type = "string", enum = { "text" } }, text = string }, { "type", "text" }),
		object(
			{ type = { type = "string", enum = { "image" } }, data = string, mime = string },
			{ "type", "data", "mime" }
		),
	},
}

local tool_result_content = {
	oneOf = {
		string,
		{ type = "array", items = tool_result_block },
	},
}

local tool_result = {
	oneOf = {
		string,
		object({
			content = tool_result_content,
			is_error = boolean,
			terminate = boolean,
			details = {},
		}, { "content" }),
	},
}

return {
	["tools"] = {
		doc = "Tool declaration registry, sandboxed execution pipeline, and dynamic tool registration.",
		essential = true,
		methods = {
			register = {
				doc = "Register a tool owned by the caller; released on disposer/release or disconnect. "
					.. "Remote registrations force `unconfined = true` and dispatch `execute(args, ctx)` via `callback.call`.",
				expose = "both",
				access = "peer",
				scope = "host",
				poisoned = "allow",
				registration = true,
				params = object({
					name = { type = "string", minLength = 1, maxLength = 64 },
					description = { type = "string", minLength = 1 },
					parameters = { type = "object", additionalProperties = true },
					snippet = string,
					side_effect = { type = "string", enum = { "read", "write", "external" } },
					idempotent = boolean,
					concurrency_safe = boolean,
					timeout_ms = { type = "integer", minimum = 1 },
					guidelines = { type = "array", items = string },
					exposure = { type = "string", enum = { "direct", "deferred", "nested" } },
					access = {
						type = "array",
						items = object({
							kind = { type = "string", enum = { "file" } },
							op = { type = "string", enum = { "read", "write", "create", "delete" } },
							path_arg = { type = "string", minLength = 1 },
							recursive = boolean,
						}, { "kind", "op", "path_arg", "recursive" }),
					},
				}, { "name", "description", "parameters" }),
				order = { "name", "..." },
				callbacks = {
					execute = {
						type = "fun(args: table, ctx?: mare.ToolContext): mare.ToolResult|string",
						params = object({
							args = { type = "object", additionalProperties = true },
							ctx = object({
								call_id = string,
								idempotency_key = string,
								cwd = string,
							}, nil, true),
						}, { "args" }),
						order = { "args", "ctx" },
						result = tool_result,
						update = object({ output = string }, nil, true),
						optional = false,
					},
				},
				lua = {
					description = "string|fun(): string",
					parameters = "table|fun(model?: mare.Model): table",
					admit = "fun(): boolean|string|nil",
					summary = "string|fun(args: table): string",
					render = "fun(...): any",
					enabled = "boolean|fun(model?: mare.Model): boolean",
					concurrency_safe = "boolean|fun(args: table): boolean",
					command = "table",
					freeform = "table",
					param_order = "string[]",
					sensitive_inputs = "string[]",
					timeout_policy = '"managed"',
					timeout_ms = "number|boolean",
					guidelines = "string[]|fun(): string[]",
					allow_nested = "boolean",
					output_schema = "table",
					defer_loading = "boolean",
					examples = "table[]",
					display = "table",
					unconfined = "boolean",
					command_tool = "boolean",
					permission_request = "boolean",
					terminate = "boolean",
					defer = "boolean",
					search = "table",
					is_current = "fun(): boolean",
					access = "fun(args: table, ctx?: table): table[]",
				},
			},
			snippets = { poisoned = "allow" },
			shadow = { poisoned = "allow" },
			command = { poisoned = "deny" },
			get = { poisoned = "allow" },
			list = { poisoned = "allow" },
			definitions = { poisoned = "allow" },
			bind_declarations = { poisoned = "allow" },
			execute = { poisoned = "deny" },
			edit_mode = { poisoned = "allow" },
			observe = { poisoned = "allow" },
			observation = { poisoned = "allow" },
			fs_guard = { poisoned = "allow" },
			fs_commit = { poisoned = "deny" },
			with_file_lock = { poisoned = "allow" },
			readonly = { poisoned = "allow" },
			side_effect = { poisoned = "allow" },
			disable = { poisoned = "allow" },
			enable = { poisoned = "allow" },
			shell_command = { poisoned = "deny" },
			shell = { poisoned = "allow" },
			process_env = { poisoned = "allow" },
			register_executor = { poisoned = "allow" },
			touch = { poisoned = "allow" },
			env_policy = { optional = true, poisoned = "allow" },
			executor = { optional = true, poisoned = "allow" },
			register_search_source = { optional = true, poisoned = "allow" },
			concurrency_safe = { expose = "spi", poisoned = "allow" },
			cwd = { expose = "spi", poisoned = "allow" },
			generation = { expose = "spi", poisoned = "allow" },
			has_dynamic_admission = { expose = "spi", poisoned = "allow" },
			invalidate = { expose = "spi", poisoned = "allow" },
			is_disabled = { expose = "spi", poisoned = "allow" },
			note_read = { expose = "spi", poisoned = "allow" },
		},
		events = {
			["executors-changed"] = {
				doc = "Registered tool executor backends changed.",
				mode = "emit",
				expose = "lua",
				retain = "last",
				data = object({
					id = string,
					kind = { type = "string", enum = { "registered", "removed" } },
					api_version = integer,
				}, { "id", "kind" }),
			},
			["loaded"] = {
				doc = "Deferred tools were dynamically loaded via tool_search.",
				mode = "emit",
				expose = "lua",
				data = object({ tools = { type = "array", items = string } }, { "tools" }),
			},
		},
	},
}
