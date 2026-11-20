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
	input_id = { type = "string", description = "Stable queued input id." },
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
}, { "input_id", "delivery", "text", "images" })
return {
	["agent"] = {
		essential = true,
		doc = "Agent turns, queues, activity, and session state.",
		errors = {
			unknown_input = { doc = "no queued input with that input_id in this session" },
		},
		methods = {
			prompt = { access = "peer" },
			try_prompt = { access = "peer" },
			steer = { access = "peer" },
			follow_up = { access = "peer" },
			cancel = { access = "peer", poisoned = "allow" },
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
			delete_queued = {
				doc = "Remove one queued input by input_id and return its item metadata.",
				expose = "both",
				scope = "session",
				params = object({ input_id = string }, { "input_id" }),
				order = { "input_id" },
				result = queue_item,
				errors = { "unknown_input" },
			},
			queue_clear = {
				doc = "Clear both steer and follow-up queues without cancelling the running turn.",
				expose = "both",
				scope = "session",
				params = object({}),
				result = object({ cancelled = { type = "array", items = queue_item } }, { "cancelled" }),
			},
			prepare_commit = { access = "peer" },
			busy = { access = "peer", poisoned = "allow" },
			messages = { access = "peer", poisoned = "allow" },
			list_messages = {
				doc = "List messages currently in the agent model context for the open session.",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({}),
				result = list_of({ type = "object", additionalProperties = true }),
			},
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
		events = {
			["activity-changed"] = {
				doc = "An agent activity provider was registered or removed.",
				mode = "emit",
				expose = "spi",
				retain = "last",
				data = object({
					namespace = string,
					kind = { type = "string", enum = { "registered", "removed" } },
				}, { "namespace", "kind" }),
				example = { namespace = "tools", kind = "registered" },
			},
			["approval-dialog"] = {
				doc = "Interactive parent approval dialog request for a child subagent action.",
				mode = "bail",
				expose = "spi",
				data = object({
					call = { type = "object", additionalProperties = true },
					info = { type = "object", additionalProperties = true },
					verdict = { type = "object", additionalProperties = true },
					rule = { type = "object", additionalProperties = true },
				}, nil, true),
				result = object({
					choice = {
						type = "string",
						enum = { "allow", "allow_session", "allow_amend", "deny", "abort" },
					},
					reason = string,
				}, { "choice" }, true),
			},
			["approval-queue"] = {
				doc = "Pending subagent approval queue updated.",
				mode = "emit",
				expose = "lua",
				data = object({
					pending = { type = "array", items = { type = "object", additionalProperties = true } },
				}, { "pending" }),
			},
			["child-approval"] = {
				doc = "A child subagent approval prompt was opened on the parent.",
				mode = "emit",
				expose = "spi",
				data = object({
					origin = { type = "object", additionalProperties = true },
					request_id = { type = { "string", "integer" } },
				}, nil, true),
			},
			["commit"] = {
				doc = "An agent turn commit point was queued or started.",
				mode = "emit",
				expose = "spi",
				scope = "turn",
				data = object({
					turn_id = string,
					kind = { type = "string", enum = { "queued", "started" } },
				}, { "turn_id", "kind" }),
			},
			["messages-replaced"] = {
				doc = "The active conversation message array was replaced.",
				mode = "emit",
				expose = "spi",
				emitters = { "session", "compact" },
				data = object({
					messages = { type = "array", items = { type = "object", additionalProperties = true } },
				}, { "messages" }),
			},
			["request-resumed"] = {
				doc = "An interrupted request was queued for automatic recovery.",
				mode = "emit",
				expose = "spi",
				data = object({
					request_id = string,
					attempt = integer,
					clean = { type = "boolean" },
				}, { "request_id", "attempt" }),
			},
			["settled"] = {
				doc = "Agent settled after a turn ended (busy is false once draining finishes).",
				mode = "emit",
				expose = "spi",
				data = object({
					turn_id = string,
					busy = { type = "boolean" },
				}, { "busy" }),
			},
			["step-committed"] = {
				doc = "A model step was durably committed to session storage.",
				mode = "emit",
				expose = "spi",
				scope = "turn",
				data = object({
					id = string,
					step = { type = "object", additionalProperties = true },
					turn_id = string,
				}, { "id", "step", "turn_id" }),
			},
			["step-ready"] = {
				doc = "Policy gate checked before admitting each agent step.",
				mode = "policy",
				expose = "lua",
			},
			["turn-stopping"] = {
				doc = "Decide whether an idle agent turn should continue instead of stopping.",
				mode = "bail",
				expose = "spi",
				scope = "turn",
				data = object({
					message = { type = "object", additionalProperties = true },
					turn = integer,
					turn_id = string,
					cancel = { type = "object", additionalProperties = true },
				}, { "turn", "turn_id" }, true),
			},
			["frontend-route"] = {
				doc = "Allow an active UI or side-conversation mode to intercept agent frontend operations.",
				mode = "bail",
				expose = "spi",
				data = object({
					op = {
						type = "string",
						enum = { "prompt", "continue", "steer", "follow_up", "cancel", "busy", "state" },
					},
					text = string,
					opts = { type = "object", additionalProperties = true },
				}, { "op" }, true),
			},
		},
	},
}
