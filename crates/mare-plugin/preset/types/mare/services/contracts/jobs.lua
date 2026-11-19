---@meta _
-- The `jobs` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, integer, string, boolean, list_of = S.object, S.integer, S.string, S.boolean, S.list_of
local job = object({
	id = string,
	kind = string,
	description = string,
	label = string,
	owner = string,
	status = { type = "string", enum = { "running", "completed", "failed", "killed", "interrupted" } },
	code = integer,
	signal = integer,
	background = boolean,
	started = integer,
	ended = integer,
	kill_requested = boolean,
	kill_reason = string,
	stop_unconfirmed = boolean,
	over_limit = integer,
}, { "id", "kind", "owner", "status", "started" }, true)
return {
	["jobs"] = {
		doc = "Background jobs started by bash or tracked by plugins.",
		errors = {
			unknown_job = { doc = "no job with that id" },
		},
		methods = {
			list = {
				doc = "Background jobs in start order, optionally filtered by owner.",
				expose = "both",
				access = "peer",
				params = object({ owner = string }),
				order = { "owner" },
				result = list_of(job),
			},
			read = {
				doc = "Read new output from a job since the last read (consumes it), with a trailing [status: ...] line.",
				expose = "both",
				access = "peer",
				params = object({ id = string, max_bytes = integer }, { "id" }),
				order = { "id", "..." },
				result = object({ text = string, dropped = integer, done = boolean }, { "text" }),
				errors = { "unknown_job" },
			},
			background = {
				doc = "Mark a job as backgrounded so completion emits a notification.",
				expose = "both",
				access = "primary",
				params = object({ id = string }, { "id" }),
				order = { "id" },
				result = object({}),
				errors = { "unknown_job" },
			},
			kill = {
				doc = "Request a running job to stop (SIGTERM, then SIGKILL after kill_grace_ms).",
				expose = "both",
				access = "primary",
				params = object({ id = string, reason = string, silent = boolean }, { "id" }),
				order = { "id", "reason", "..." },
				result = object({ killed = boolean }, { "killed" }),
				errors = {},
			},
			start = {},
			track = {},
			get = {},
			write = {},
		},
		events = {
			["internal-changed"] = {
				doc = "Internal job state update carrying the live in-process job handle.",
				mode = "emit",
				expose = "spi",
				retain = "last",
				data = object({ job = job }, { "job" }),
			},
		},
	},
}
