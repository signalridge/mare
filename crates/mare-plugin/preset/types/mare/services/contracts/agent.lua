---@meta _
-- The `agent` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, integer, number, boolean, list_of, page_of =
	S.object, S.string, S.integer, S.number, S.boolean, S.list_of, S.page_of

local content_part = object({
	type = {
		type = "string",
		enum = { "text", "image", "file", "audio", "video" },
		description = "Content part discriminator.",
	},
	text = { type = "string", description = "Text body for `text` parts." },
	mime = { type = "string", description = "MIME type for media or file parts." },
	data = { type = "string", description = "Base64-encoded binary payload for `image`/`audio`/`video` parts." },
	path = { type = "string", description = "Workspace path for `file` or local `image` parts." },
	name = { type = "string", description = "Optional display filename for `file` parts." },
	duration_secs = { type = "number", description = "Duration in seconds for `audio`/`video` parts." },
	transcription = { type = "string", description = "Optional transcript for `audio` parts." },
}, { "type" })

local content_input = {
	type = { "string", "array" },
	items = content_part,
}

local expected_session = object({
	session_id = string,
	session_epoch = string,
}, { "session_id", "session_epoch" })

local queue_image = object({
	mime = { type = "string", description = "MIME type of the queued image attachment." },
	path = { type = "string", description = "Optional workspace path of the image." },
	size = { type = "integer", description = "Optional byte length of the image." },
	data = {
		type = "string",
		description = "Base64 payload (included when returned by `agent.cancel` for draft recovery).",
	},
}, { "mime" })

local queue_item = object({
	input_id = { type = "string", description = "Stable queued input id." },
	lane = {
		type = "string",
		enum = { "steer", "follow_up" },
		description = "Delivery lane (`steer` or `follow_up`).",
	},
	text = { type = "string", description = "Queued input text." },
	content = {
		type = "array",
		items = { type = "object" },
		description = "Optional ordered content blocks with image bytes stripped (preserved on cancel).",
	},
	images = { type = "array", items = queue_image, description = "Queued image attachments." },
}, { "input_id", "lane", "text", "images" })

local turn_result = object({
	turn_id = { type = "string", description = "Turn identifier." },
	status = {
		type = "string",
		enum = { "completed", "cancelled", "failed", "running" },
		description = "Turn completion outcome (or `running` when `wait` timed out).",
	},
	timed_out = { type = "boolean", description = "True when `agent.wait` returned on `timeout_ms` before settlement." },
	error = { type = "string", description = "Error message when `status` is `failed` or `cancelled`." },
	error_kind = { type = "string", description = "Classified failure kind when present." },
	termination_reason = {
		type = "string",
		description = "Turn termination reason (`stop`, `aborted`, `error`, etc.).",
	},
	save_warning = {
		type = "string",
		description = "Quarantine/save failure warning when another error took precedence.",
	},
	usage = { type = "object", description = "Aggregated token/cost usage for the turn." },
	text = { type = "string", description = "Final assistant text produced during the turn." },
	messages = { type = "array", items = { type = "object" }, description = "Session messages visible at turn end." },
	structured = { description = "Validated structured output when `output_schema` was supplied." },
	not_sent = { type = "boolean", description = "True when the prompt failed before reaching the provider." },
	started_at = { type = "integer", description = "Unix epoch milliseconds when the turn started." },
	completed_at = { type = "integer", description = "Unix epoch milliseconds when the turn finished." },
}, { "turn_id", "status", "started_at" })

return {
	["agent"] = {
		essential = true,
		doc = "Agent turns, queues, activity, and session state.",
		errors = {
			unknown_input = { doc = "no queued input with that id in this session" },
			no_active_turn = { doc = "no turn is currently active" },
			turn_mismatch = {
				doc = "the active turn id did not match expected_turn_id",
				data = object({ turn_id = string }, { "turn_id" }),
			},
			no_pending_work = { doc = "no interrupted turn or queued inputs to continue" },
			rejected = { doc = "admission refused the turn in the current state or model configuration" },
		},
		methods = {
			prompt = {
				doc = "Submit user input to the agent (queued inputs enter follow_up by default, or steer via `agent.steer`); starts a turn when idle, or handles busy state via `when_busy` (`queue` default, or `reject`).",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					input = content_input,
					when_busy = { type = "string", enum = { "queue", "reject" } },
					request_id = string,
					expected_session = expected_session,
					output_schema = { type = "object" },
					system = string,
					tools = { type = "array", items = { type = { "string", "object" } } },
					source = string,
					effort = string,
				}, { "input" }),
				order = { "input", "..." },
				result = object({
					status = { type = "string", enum = { "started", "queued" } },
					turn_id = string,
					input_id = string,
					duplicate = boolean,
				}, { "status" }),
				errors = { "rejected" },
			},
			steer = {
				doc = "Inject steering input into the currently running turn.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					input = content_input,
					expected_turn_id = string,
					request_id = string,
					source = string,
				}, { "input" }),
				order = { "input", "..." },
				result = object({
					input_id = string,
					duplicate = boolean,
				}, { "input_id" }),
				errors = { "no_active_turn", "turn_mismatch" },
			},
			cancel = {
				doc = "Cancel or halt the active turn (optionally checking `turn_id` and/or clearing queued inputs) and return any removed queued items.",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({
					turn_id = string,
					clear_queue = boolean,
					mode = { type = "string", enum = { "cancel", "halt" } },
					reason = string,
					request_id = string,
				}),
				order = { "..." },
				result = object({
					turn_id = string,
					removed = { type = "array", items = queue_item },
					duplicate = boolean,
				}, { "removed" }),
			},
			continue = {
				doc = "Resume an interrupted turn or run queued inputs (`steer` and `follow_up`).",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					expected_session = expected_session,
					output_schema = { type = "object" },
					system = string,
					tools = { type = "array", items = { type = { "string", "object" } } },
					source = string,
					effort = string,
				}),
				order = { "..." },
				result = object({
					turn_id = string,
				}, { "turn_id" }),
				errors = { "no_pending_work", "rejected" },
			},
			wait = {
				doc = "Block until the specified (or active) turn settles and return its `Turn` snapshot.",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({
					turn_id = string,
					timeout_ms = integer,
				}),
				order = { "turn_id", "..." },
				result = turn_result,
			},
			get = {
				doc = "Snapshot of current agent activity (`busy`, `turn_id`, `queued` count, `model`, `effort`, `activity`).",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({}),
				result = object({
					busy = boolean,
					turn_id = string,
					session_id = string,
					queued = integer,
					message_count = integer,
					model = string,
					effort = string,
					turn_cancelled = boolean,
					interrupted = boolean,
					activity = object({
						extra = { type = "object", description = "Registered plugin activity snapshots (projected)." },
						extra_errors = {
							type = "object",
							description = "Errors from failed activity snapshot providers.",
						},
					}, { "extra", "extra_errors" }),
				}, { "busy", "queued" }),
			},
			list_queue = {
				doc = "Queued inputs in delivery order (steer items first, then follow-ups; image metadata only).",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({}),
				result = list_of(queue_item),
			},
			update_queued = {
				doc = "Update the content and/or lane of one queued input item.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({
					input_id = string,
					input = content_input,
					lane = { type = "string", enum = { "steer", "follow_up" } },
				}, { "input_id" }),
				order = { "input_id", "..." },
				result = queue_item,
				errors = { "unknown_input" },
			},
			delete_queued = {
				doc = "Remove one queued input item by `input_id`.",
				expose = "both",
				access = "primary",
				scope = "session",
				params = object({ input_id = string }, { "input_id" }),
				order = { "input_id" },
				result = object({}),
				errors = { "unknown_input" },
			},
			list_messages = {
				doc = "Current conversation messages visible to the model (optionally paginated by cursor and limit).",
				expose = "both",
				access = "peer",
				scope = "session",
				poisoned = "allow",
				params = object({
					cursor = string,
					limit = integer,
				}),
				order = { "..." },
				result = page_of({ type = "object" }),
			},
			submit = {
				doc = "Submit prompt or queued input with in-process host, UI, and transition options.",
				expose = "spi",
			},
			steer_input = {
				doc = "Inject steering input with in-process attachment and custom-message options.",
				expose = "spi",
			},
			resume = {
				doc = "Resume an interrupted turn or follow-up queue with internal transition options.",
				expose = "spi",
			},
			rewrite_queued = {
				doc = "Update a queued input item with in-process image attachment options.",
				expose = "spi",
			},
			messages = {
				doc = "Raw lossless conversation messages array for bounded in-process host inspection.",
				expose = "spi",
				poisoned = "allow",
			},
			prepare_commit = {},
			activity = { poisoned = "allow" },
			register_activity = {},
			set_messages = {},
			adopt_session = {},
			session_revision = {},
			check_session_revision = {},
			set_tool_states = {},
			set_pending_request = {},
			pending_request = { poisoned = "allow" },
			append = {},
			persist_error = { poisoned = "allow" },
			notify = {},
			interrupted = { poisoned = "allow" },
			set_session_id = {},
			set_queued = {},
			queue_custom = { optional = true },
			step_participant = { optional = true },
			step_state = { optional = true },
			step_preview = { optional = true },
			baseline_cut = {
				doc = "Non-yielding snapshot cut of agent runtime state and active turn items.",
				expose = "spi",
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
						enum = { "prompt", "continue", "steer", "follow_up", "cancel", "wait", "busy", "state", "get" },
					},
					text = string,
					opts = { type = "object", additionalProperties = true },
				}, { "op" }, true),
			},
		},
	},
}
