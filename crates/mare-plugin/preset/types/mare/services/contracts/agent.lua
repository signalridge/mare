---@meta _
-- The `agent` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer, list_of = S.object, S.string, S.integer, S.list_of
local queue_image = object({
	mime = { type = "string", description = "MIME type of the queued image attachment." },
	path = { type = "string", description = "Optional workspace path of the image." },
	size = { type = "integer", description = "Optional byte length of the image." },
}, { "mime" })
local queue_item = object({
	id = { type = "string", description = "Stable queued input id." },
	delivery = {
		type = "string",
		enum = { "steer", "follow_up" },
		description = "Delivery lane (`steer` or `follow_up`).",
	},
	text = { type = "string", description = "Queued input text." },
	content = {
		type = "array",
		items = { type = "object" },
		description = "Optional ordered content blocks with image bytes stripped.",
	},
	images = { type = "array", items = queue_image, description = "Queued image attachment metadata." },
}, { "id", "delivery", "text", "images" })
return {
	["agent"] = {
		essential = true,
		doc = "Agent turns, queues, activity, and session state.",
		events = {
			["step-ready"] = {
				doc = "Policy gate checked before admitting each agent step.",
				mode = "policy",
				expose = "lua",
			},
		},
		errors = {
			queue_item_not_found = { doc = "no queued input with that id in this session" },
		},
		methods = {
			prompt = { access = "peer" },
			try_prompt = { access = "peer" },
			steer = { access = "peer" },
			follow_up = { access = "peer" },
			abort = { access = "peer", poisoned = "allow" },
			abort_turn = { access = "peer" },
			queued = { access = "peer", poisoned = "allow" },
			edit_queued = { access = "peer" },
			move_queued = { access = "peer" },
			queue_list = {
				doc = "Queued inputs in delivery order (steer items first, then follow-ups; image metadata only, unpaged as queues are small).",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({}),
				result = list_of(queue_item),
			},
			queue_remove = {
				doc = "Remove one queued input by id and return its item metadata.",
				expose = "both",
				scope = "session",
				params = object({ id = string }, { "id" }),
				order = { "id" },
				result = queue_item,
				errors = { "queue_item_not_found" },
			},
			queue_clear = {
				doc = "Clear both steer and follow-up queues without cancelling the running turn.",
				expose = "both",
				scope = "session",
				params = object({}),
				result = object({ cancelled = { type = "array", items = queue_item } }, { "cancelled" }),
			},
			prepare_commit = { access = "peer" },
			halt = { access = "peer", poisoned = "allow" },
			busy = { access = "peer", poisoned = "allow" },
			messages = { access = "peer", poisoned = "allow" },
			activity = { access = "peer" },
			register_activity = { access = "peer" },
			set_messages = { access = "peer" },
			adopt_session = { access = "peer" },
			session_revision = { access = "peer" },
			check_session_revision = { access = "peer" },
			set_tool_states = { access = "peer" },
			set_pending_request = { access = "peer" },
			pending_request = { access = "peer", poisoned = "allow" },
			append = { access = "peer" },
			state = { access = "peer", poisoned = "allow" },
			persist_error = { access = "peer", poisoned = "allow" },
			notify = { access = "peer" },
			-- provider methods the old name-only list missed (callers: session/load_helpers.lua:337,
			-- session/transition_initial.lua:134, session/store.lua:126, session/startup.lua:20)
			interrupted = { access = "peer", poisoned = "allow" },
			set_session_id = { access = "peer" },
			set_queued = { access = "peer" },
			queue_custom = { optional = true, access = "peer" },
			continue = { optional = true, access = "peer" },
			step_participant = { optional = true, access = "peer" },
			step_state = { optional = true, access = "peer" },
			step_preview = { optional = true, access = "peer" },
			baseline_cut = {
				doc = "Non-yielding snapshot cut of agent runtime state and active turn items.",
				expose = "spi",
				access = "primary",
				scope = "host",
				baseline = true,
				poisoned = "allow",
			},
		},
	},
}
