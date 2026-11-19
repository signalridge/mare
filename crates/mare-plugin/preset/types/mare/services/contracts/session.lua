---@meta _
-- The `session` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer, boolean, list_of = S.object, S.string, S.integer, S.boolean, S.list_of
local session_snapshot = object({
	session_id = { type = "string", description = "Unique session id." },
	name = { type = "string", description = "Optional user-assigned or generated session name." },
	cwd = { type = "string", description = "Working directory of the session." },
	path = { type = "string", description = "On-disk JSONL file path when saved." },
	parent_session_id = { type = "string", description = "Parent or fork-origin session id, if any." },
	leaf_id = { type = "string", description = "Current leaf entry id when loaded." },
	loaded = { type = "boolean", description = "Whether this session is loaded in the current host." },
	status = { type = "string", enum = { "idle", "busy" }, description = "Live activity status when loaded." },
	ephemeral = { type = "boolean", description = "Whether the session is running with persistence disabled." },
	archived = { type = "boolean", description = "Whether the session is archived in the index." },
	created_at = { type = "integer", description = "Session creation timestamp in milliseconds." },
	updated_at = { type = "integer", description = "Last update timestamp in milliseconds." },
}, { "session_id", "cwd", "loaded", "created_at", "updated_at" })
session_snapshot.title = "mare.Session"
local failed_child = object({
	id = string,
	path = string,
	error = string,
}, { "error" })
return {
	["session"] = {
		essential = true,
		doc = "Session tree, persistence journal, index queries, and metadata management.",
		events = {
			["before-fork"] = {
				doc = "Policy gate evaluated before forking a session.",
				mode = "policy",
				expose = "lua",
			},
			["before-switch"] = {
				doc = "Policy gate evaluated before switching sessions.",
				mode = "policy",
				expose = "lua",
			},
			["before-tree"] = {
				doc = "Policy gate evaluated before navigating the session tree.",
				mode = "policy",
				expose = "lua",
			},
			["commit-ready"] = {
				doc = "Fail-closed policy gate before committing queued input.",
				mode = "policy",
				expose = "lua",
			},
			["mutation-ready"] = {
				doc = "Policy gate evaluated before a session transition mutates state.",
				mode = "policy",
				expose = "lua",
			},
		},
		errors = {
			revision_conflict = { doc = "the session name revision did not match expected_revision" },
			unknown_entry = { doc = "no session entry with that id in the active session" },
			active_session = { doc = "the target session is currently active; switch away or close it first" },
			partial_failure = {
				doc = "the parent session changed, but one or more child agent sessions failed",
				data = object({ failed_children = { type = "array", items = failed_child } }, { "failed_children" }),
			},
		},
		methods = {
			list = {
				doc = "List saved sessions in the index, newest first.",
				expose = "both",
				access = "peer",
				poisoned = "allow",
				params = object({
					cwd = string,
					archived = boolean,
					parent_session_id = string,
					loaded = boolean,
					all = boolean,
					limit = integer,
				}),
				order = { "..." },
				result = list_of(session_snapshot),
				errors = {},
			},
			update = {
				doc = "Rename the open session (optionally guarded by expected_revision) and return its Session snapshot.",
				expose = "both",
				scope = "session",
				params = object({
					name = string,
					expected_revision = integer,
				}, { "name" }),
				order = { "name", "..." },
				result = session_snapshot,
				errors = { "revision_conflict" },
			},
			label_item = {
				doc = "Set or clear a label on a session entry (defaults to the current leaf).",
				expose = "both",
				scope = "session",
				params = object({
					item_id = string,
					label = string,
				}, { "label" }),
				order = { "label", "..." },
				result = object({
					item_id = string,
					label = string,
				}, { "item_id" }),
				errors = { "unknown_entry" },
			},
			archive = {
				doc = "Archive a saved inactive session (and its child agent sessions) by id, unique prefix, or path.",
				expose = "both",
				params = object({ session_id = string }, { "session_id" }),
				order = { "session_id" },
				result = object({}),
				errors = { "active_session", "partial_failure" },
			},
			unarchive = {
				doc = "Restore an archived session (and its child agent sessions) by id, unique prefix, or path.",
				expose = "both",
				params = object({ session_id = string }, { "session_id" }),
				order = { "session_id" },
				result = object({}),
				errors = { "partial_failure" },
			},
			delete = {
				doc = "Permanently delete a saved inactive session (and its child agent sessions) by id, unique prefix, or path.",
				expose = "both",
				params = object({ session_id = string }, { "session_id" }),
				order = { "session_id" },
				result = object({}),
				errors = { "active_session" },
			},
			-- M5-R3 persistence SPI (internal provider plumbing, expose = "spi")
			persist_message = {
				doc = "Persist one conversation message synchronously to the session journal.",
				expose = "spi",
				access = "peer",
			},
			record_tool_state = {
				doc = "Record one tool execution phase marker synchronously.",
				expose = "spi",
				access = "peer",
			},
			tool_state = { optional = true, access = "peer" },
			record_request = {
				doc = "Record an agent/request marker synchronously.",
				expose = "spi",
				access = "peer",
			},
			record_request_end = {
				doc = "Record an agent/request-end marker synchronously.",
				expose = "spi",
				access = "peer",
			},
			record_request_aborted = {
				doc = "Record an agent/request-aborted marker synchronously.",
				expose = "spi",
				access = "peer",
			},
			prepare_children = {
				doc = "Ensure the parent session header exists before recording sub-agent transcripts.",
				expose = "spi",
				access = "peer",
				optional = true,
			},
			baseline_cut = {
				doc = "Non-yielding snapshot cut of in-memory session entries.",
				expose = "spi",
				access = "primary",
				scope = "host",
				baseline = true,
				poisoned = "allow",
			},
			-- Remaining Lua methods (migrating to typed RPC in B18b-B18d).
			-- `record` and `transition` stay primary-only (SPEC §5.8.1); read-only queries and
			-- protocol-gated switch/commit helpers are marked `access = "peer"` so peer-allowed
			-- protocol operations (e.g. `session.new`, `sandbox.reset`) are not rejected inside Lua.
			record = {},
			records = { access = "peer", poisoned = "allow" },
			set_sandbox_mode = { access = "peer" },
			set_default_sandbox_mode = { optional = true, access = "peer" },
			info = { access = "peer", poisoned = "allow" },
			available = { access = "peer", poisoned = "allow" },
			switching = { access = "peer", poisoned = "allow" },
			child = { access = "peer" },
			children = { access = "peer", poisoned = "allow" },
			short_id = { access = "peer", poisoned = "allow" },
			open_transcript = { access = "peer" },
			entries = { access = "peer", poisoned = "allow" },
			path_to = { access = "peer", poisoned = "allow" },
			leaf = { access = "peer", poisoned = "allow" },
			entry_id = { optional = true, access = "peer", poisoned = "allow" },
			id_of = { optional = true, access = "peer", poisoned = "allow" },
			file_changes = { optional = true, access = "peer", poisoned = "allow" },
			load = { access = "peer" },
			new = { access = "peer" },
			set_leaf = { access = "peer" },
			set_name = { access = "peer" },
			rewind = { access = "peer" },
			rewind_conversation = { access = "peer" },
			fork = { access = "peer" },
			commit = { access = "peer" },
			append_compaction = { access = "peer" },
			append_prune = { access = "peer" },
			transition = {},
			live_snapshot = { optional = true, access = "peer", poisoned = "allow" },
			claim_operation = { optional = true, access = "peer" },
			release_operation = { optional = true, access = "peer", poisoned = "allow" },
			hold = { optional = true, access = "peer" },
			commit_step = { optional = true, access = "peer" },
		},
	},
}
