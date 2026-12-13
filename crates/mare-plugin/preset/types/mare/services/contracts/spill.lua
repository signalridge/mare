---@meta _
-- The `spill` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, integer, string, boolean = S.object, S.integer, S.string, S.boolean
local save_ref = object({
	spill_id = string,
	size = integer,
}, { "spill_id", "size" })
local read_result = object({
	content = string,
	data_base64 = string,
	next_offset = integer,
	size = integer,
})
return {
	["spill"] = {
		doc = "Session-owned recovery spill storage.",
		errors = {
			unknown_spill = {
				doc = "no spill object with that spill_id exists, or it was released or owned by another session",
			},
		},
		methods = {
			save = {
				doc = "Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({
					content = string,
					data_base64 = string,
				}),
				order = { "..." },
				result = save_ref,
			},
			read = {
				doc = 'Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill object.',
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					spill_id = string,
					encoding = { type = "string", enum = { "text", "base64" } },
					offset = integer,
					limit = integer,
				}, { "spill_id" }),
				order = { "spill_id", "..." },
				result = read_result,
				errors = { "unknown_spill" },
			},
			delete = {
				doc = "Invalidate and delete a session-owned spill object.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({ spill_id = string }, { "spill_id" }),
				order = { "spill_id" },
				result = object({}),
				errors = { "unknown_spill" },
			},
			save_owned = {
				doc = "Save UTF-8 text owned by an explicit `session_id` (Lua-only; includes host `path`).",
				expose = "lua",
				lua_unchecked = true,
				lua = {
					session_id = "string",
					content = "string",
					opts = "mare.SpillSaveOpts?",
				},
				order = { "session_id", "content", "opts" },
				result = { type = "object", additionalProperties = true },
				lua_result = "mare.SpillServiceRef",
			},
			save_file = {
				doc = "Adopt a UTF-8 file by streaming from disk under `session_id` without buffering in Lua (Lua-only).",
				expose = "lua",
				optional = true,
				lua_unchecked = true,
				lua = {
					session_id = "string",
					src_path = "string",
					opts = "mare.SpillSaveFileOpts?",
				},
				order = { "session_id", "src_path", "opts" },
				result = { type = "object", additionalProperties = true },
				lua_result = "mare.SpillServiceRef",
			},
			share = {
				doc = "Share spill inheritance from `source_session_id` to forked `fork_session_id` (Lua-only).",
				expose = "lua",
				optional = true,
				lua_unchecked = true,
				lua = {
					source_session_id = "string",
					fork_session_id = "string",
				},
				order = { "source_session_id", "fork_session_id" },
				result = { type = "null" },
			},
			inherits = {
				doc = "Whether `child_session_id` equals or inherits from `ancestor_session_id` (Lua-only).",
				expose = "lua",
				optional = true,
				lua_unchecked = true,
				lua = {
					child_session_id = "string",
					ancestor_session_id = "string",
				},
				order = { "child_session_id", "ancestor_session_id" },
				result = boolean,
			},
			save_bytes = {
				doc = "Save raw binary bytes (max 8 MiB) owned by an explicit `session_id` (Lua-only; includes host `path`).",
				expose = "lua",
				lua_unchecked = true,
				lua = {
					session_id = "string",
					bytes = "string",
					opts = "mare.SpillSaveOpts?",
				},
				order = { "session_id", "bytes", "opts" },
				result = { type = "object", additionalProperties = true },
				lua_result = "mare.SpillServiceRef",
			},
			read_owned = {
				doc = "Read UTF-8 text owned by an explicit `session_id` (Lua-only).",
				expose = "lua",
				lua_unchecked = true,
				lua = {
					session_id = "string",
					spill_id = "string",
					opts = "{offset?: integer, limit?: integer}?",
				},
				order = { "session_id", "spill_id", "opts" },
				result = object({ content = string, next_offset = integer }, { "content" }, true),
			},
			read_bytes = {
				doc = "Read raw binary bytes owned by an explicit `session_id` (Lua-only; used by UI image materializers).",
				expose = "lua",
				lua_unchecked = true,
				lua = {
					session_id = "string",
					spill_id = "string",
					opts = "{offset?: integer, limit?: integer}?",
				},
				order = { "session_id", "spill_id", "opts" },
				result = object({ bytes = string, next_offset = integer, size = integer }, { "bytes", "size" }, true),
			},
			delete_owned = {
				doc = "Delete a spill object owned by an explicit `session_id` (Lua-only).",
				expose = "lua",
				lua_unchecked = true,
				lua = {
					session_id = "string",
					spill_id = "string",
				},
				order = { "session_id", "spill_id" },
				result = boolean,
			},
		},
	},
}
