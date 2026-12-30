---@meta _
-- The `environments` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean, integer = S.object, S.string, S.boolean, S.integer
local env_entry = object({
	env_id = string,
	kind = string,
	cwd = string,
	status = string,
	fingerprint = string,
	current = boolean,
	executor_version = string,
}, { "env_id", "kind", "cwd", "status", "fingerprint", "current" }, true)
return {
	["environments"] = {
		doc = "Declared remote execution environments and the session's current binding.",
		events = {
			["changed"] = {
				doc = "An environment handle changed connection status.",
				mode = "emit",
				scope = "session",
				retain = "last",
				data = object({
					env_id = string,
					status = string,
					fingerprint = string,
					epoch = integer,
					reason = string,
				}, { "env_id", "status", "fingerprint", "epoch" }, true),
			},
			["bound"] = {
				doc = "The session bound to an execution environment.",
				mode = "emit",
				scope = "session",
				data = object({
					env_id = string,
					cwd = string,
					fingerprint = string,
				}, { "env_id", "cwd", "fingerprint" }, true),
			},
		},
		methods = {
			declare = {
				doc = "Declare a remote execution environment for this VM; returns an owner-scoped disposer.",
				lua_unchecked = true,
				params = object({
					env_id = string,
					decl = object({}, nil, true),
				}, { "env_id", "decl" }),
				order = { "env_id", "decl" },
				result = object({}, nil, true),
				lua_result = { "fun()" },
			},
			list = {
				doc = "List declared environments with their cwd, status, fingerprint, and current flag.",
				params = object({}),
				result = { type = "array", items = env_entry },
			},
			current = {
				doc = "Return the session's current environment binding and target handle (`local` when unbound).",
				lua_unchecked = true,
				params = object({}),
				result = object({
					env_id = string,
					cwd = string,
					fingerprint = string,
				}, { "env_id", "cwd", "fingerprint" }, true),
				lua_result = {
					"{env_id: string, cwd: string, fingerprint: string, target?: mare.Target, kind?: string, status?: string, missing?: boolean, changed?: boolean}",
				},
			},
			use = {
				doc = "Bind the current session to `env_id` (with optional `cwd`) before the first turn.",
				params = object({
					env_id = string,
					cwd = string,
				}, { "env_id" }),
				order = { "env_id", "cwd" },
				result = { oneOf = { boolean, { type = "null" } } },
				lua_result = { "true|nil", "string?" },
			},
			resolve = {
				doc = "Open (if needed, bounded by connect_timeout_ms and optional cancel token) and return the target handle for `env_id` or the current binding.",
				lua_unchecked = true,
				params = object({
					env_id = string,
					cancel = object({}, nil, true),
				}),
				order = { "env_id", "cancel" },
				lua = { cancel = "mare.Token?" },
				result = object({}, nil, true),
				lua_result = { "mare.Target|nil", "string?", "string?" },
			},
			child_binding = {
				doc = "Return the binding a subagent inherits from this session, or nil when running locally.",
				params = object({}),
				result = {
					oneOf = {
						object({
							env_id = string,
							cwd = string,
							fingerprint = string,
						}, { "env_id", "cwd", "fingerprint" }),
						{ type = "null" },
					},
				},
			},
			snapshot = {
				doc = "Return the prefetched facts (`info`, `instructions`, `skills`, `status`) for the bound environment.",
				lua_unchecked = true,
				params = object({}),
				result = object({
					status = string,
				}, { "status" }, true),
				lua_result = {
					"{info?: mare.TargetInfo, instructions?: table[], skills?: table[], status: string, error?: string, error_code?: string}",
				},
			},
		},
	},
}
