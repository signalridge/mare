---@meta _
-- The `spill` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, integer, string, boolean, list_of = S.object, S.integer, S.string, S.boolean, S.list_of
local backend_info = object({
	name = string,
	selected = boolean,
}, { "name", "selected" })
local save_ref = object({
	handle = string,
	size = integer,
}, { "handle", "size" })
local read_result = object({
	content = string,
	data_base64 = string,
	more = boolean,
	next_byte = integer,
	size = integer,
}, { "more", "next_byte" })
return {
	["spill"] = {
		doc = "Session-owned recovery spill storage and storage backends.",
		events = {
			["backends-changed"] = {
				doc = "Registered spill storage backends changed.",
				mode = "emit",
				expose = "lua",
				retain = "last",
				data = object({ name = string, kind = string }, { "name", "kind" }),
			},
		},
		errors = {
			unknown_backend = { doc = "no spill backend is registered under that name" },
			invalid_handle = { doc = "the spill handle is missing, malformed, released or owned by another session" },
		},
		methods = {
			list_backends = {
				doc = "Registered spill storage backends, with which one is currently selected.",
				expose = "both",
				access = "primary",
				scope = "host",
				params = object({}),
				order = {},
				result = list_of(backend_info),
			},
			save = {
				doc = "Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({
					content = string,
					data_base64 = string,
					backend = string,
				}),
				order = { "..." },
				result = save_ref,
				errors = { "unknown_backend" },
			},
			read = {
				doc = 'Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill handle.',
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({
					handle = string,
					encoding = { type = "string", enum = { "text", "base64" } },
					offset = integer,
					limit = integer,
					cursor = integer,
				}, { "handle" }),
				order = { "handle", "..." },
				result = read_result,
				errors = { "unknown_backend", "invalid_handle" },
			},
			remove = {
				doc = "Invalidate and remove a session-owned spill handle.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({ handle = string }, { "handle" }),
				order = { "handle" },
				result = object({}),
				errors = { "unknown_backend", "invalid_handle" },
			},
			register = {
				doc = "Register a named spill backend; removed automatically on disposal.",
				expose = "lua",
				access = "primary",
				registration = true,
				lua = {
					name = "string",
					backend = "mare.LocalSpill",
				},
				order = { "name", "backend" },
			},
			save_owned = {
				doc = "Save UTF-8 text owned by an explicit `session_id` (Lua-only; includes host `path`).",
				expose = "lua",
				access = "primary",
				lua = {
					session_id = "string",
					content = "string",
					opts = "(mare.SpillSaveOpts|{backend?: string})?",
				},
				order = { "session_id", "content", "opts" },
			},
			save_bytes = {
				doc = "Save raw binary bytes (max 8 MiB) owned by an explicit `session_id` (Lua-only; includes host `path`).",
				expose = "lua",
				access = "primary",
				lua = {
					session_id = "string",
					bytes = "string",
					opts = "(mare.SpillSaveOpts|{backend?: string})?",
				},
				order = { "session_id", "bytes", "opts" },
			},
			read_owned = {
				doc = "Read UTF-8 text owned by an explicit `session_id` (Lua-only).",
				expose = "lua",
				access = "primary",
				lua = {
					session_id = "string",
					handle = "string",
					opts = "{offset?: integer, limit?: integer, cursor?: integer}?",
				},
				order = { "session_id", "handle", "opts" },
			},
			read_bytes = {
				doc = "Read raw binary bytes owned by an explicit `session_id` (Lua-only; used by UI image materializers).",
				expose = "lua",
				access = "primary",
				lua = {
					session_id = "string",
					handle = "string",
					opts = "{cursor?: integer, limit?: integer}?",
				},
				order = { "session_id", "handle", "opts" },
			},
			remove_owned = {
				doc = "Remove a spill handle owned by an explicit `session_id` (Lua-only).",
				expose = "lua",
				access = "primary",
				lua = {
					session_id = "string",
					handle = "string",
				},
				order = { "session_id", "handle" },
			},
		},
	},
}
