---@meta _
-- The `subagent` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer, boolean, list_of = S.object, S.string, S.integer, S.boolean, S.list_of
local subagent_status = { type = "string", enum = { "running", "completed", "failed", "cancelled" } }
local subagent_info = object({
	session_id = { type = "string", description = "Unique session id of the subagent." },
	name = string,
	label = string,
	run_id = string,
	seq = integer,
	task = string,
	parent_session_id = string,
	status = subagent_status,
	started_at_ms = integer,
	ended_at_ms = integer,
	error = string,
}, { "session_id", "status", "started_at_ms" })
subagent_info.title = "mare.SubagentInfo"
local subagent_wait_result = object({
	session_id = { type = "string", description = "Unique session id of the subagent." },
	status = subagent_status,
	timed_out = boolean,
	text = string,
	messages = { type = "array", items = { type = "object" } },
	usage = { type = "object" },
	error = string,
}, { "session_id", "status", "timed_out" })
subagent_wait_result.title = "mare.SubagentWaitResult"
return {
	["subagent"] = {
		doc = "Isolated child subagents running in host-managed VMs and tasks.",
		errors = {
			unknown_subagent = { doc = "no subagent with that session_id or name in this host" },
			duplicate_name = { doc = "another subagent already has that name" },
			spawn_rejected = { doc = "subagent could not be spawned (limit reached, tree closed, or invalid options)" },
			steer_rejected = { doc = "steering queue for that subagent is full" },
		},
		methods = {
			spawn = {
				doc = "Spawn an isolated child subagent and return its subagent info.",
				expose = "both",
				access = "peer",
				params = object({
					prompt = string,
					name = string,
					label = string,
					run_id = string,
					seq = integer,
					phase = string,
					task = string,
					model = string,
					effort = string,
					system = string,
					persona = string,
					sections = { type = "array", items = { type = "object" } },
					cwd = string,
					tools = { type = "array", items = string },
					messages = { type = "array", items = { type = "object" } },
					config = { type = "object" },
					params = { type = "object" },
					output_schema = { type = "object" },
				}, { "prompt" }),
				order = { "..." },
				result = subagent_info,
				errors = { "duplicate_name", "spawn_rejected" },
			},
			list = {
				doc = "List subagents spawned in this host (optionally paginated by cursor and limit).",
				expose = "both",
				access = "peer",
				params = object({ cursor = string, limit = integer }),
				order = { "..." },
				result = list_of(subagent_info),
			},
			get = {
				doc = "Get a subagent by its child session_id (or unique name).",
				expose = "both",
				access = "peer",
				params = object({ session_id = string }, { "session_id" }),
				order = { "session_id" },
				result = subagent_info,
				errors = { "unknown_subagent" },
			},
			wait = {
				doc = "Wait for a subagent to finish (non-consuming; timeout or cancellation does not cancel the child).",
				expose = "both",
				access = "peer",
				params = object({ session_id = string, timeout_ms = integer }, { "session_id" }),
				order = { "session_id", "..." },
				result = subagent_wait_result,
				errors = { "unknown_subagent" },
			},
			steer = {
				doc = "Deliver steering input to a running subagent.",
				expose = "both",
				access = "peer",
				params = object({ session_id = string, text = string }, { "session_id", "text" }),
				order = { "session_id", "text" },
				result = object({ delivered = boolean }, { "delivered" }),
				errors = { "unknown_subagent", "steer_rejected" },
			},
			cancel = {
				doc = "Request cancellation of a subagent and its descendants.",
				expose = "both",
				access = "peer",
				params = object({ session_id = string }, { "session_id" }),
				order = { "session_id" },
				result = object({ cancelled = boolean }, { "cancelled" }),
				errors = { "unknown_subagent" },
			},
		},
	},
}
