-- jobs: background tasks (SPEC §5.7, after dsh jobs/jobs + jobs/tool-jobs).
-- Processes and their output buffers live in Rust (mare.proc.start: bounded ring, absolute
-- offsets); this plugin owns ids, ownership, the job_* tools, completion notifications,
-- session records and the UI. Anything with the handle interface below can be tracked, so
-- sub-agents or terminals can register as jobs too:
--   handle:status() -> {state="running"|"exited", code, signal, elapsed_ms, unread}
--   handle:read{max_bytes} -> {text, dropped, done}     (consuming cursor)
--   handle:tail(n) -> string                            (non-consuming, live view)
--   handle:wait{timeout_ms, cancel} -> status           handle:kill(signal)
--
-- Events (emit): jobs/changed {job}

return {
	name = "jobs",
	inject = { "tools" },
	optional = { "agent", "session", "commands" },
	provide = { "jobs" },
	config_types = { max_wakeups = "number" },
	config = {
		buffer_bytes = 1024 * 1024, -- ring buffer per job
		max_running = 8, -- concurrent jobs per agent
		max_jobs = 64, -- jobs kept in total; finished ones beyond this are pruned, least recently used first (Codex)
		wait_timeout_ms = 30000, -- job_output wait default
		max_wait_ms = 600000, -- job_output wait cap
		read_max_bytes = 50 * 1024, -- job_output returns at most this much per call
		notify_inline_bytes = 2048, -- completion notices include output up to this size
		max_wakeups = nil, -- consecutive wake-ups of an idle agent without user input (nil = no limit)
		batch_ms = 50, -- jobs finishing within this window share one notification
		kill_grace_ms = 3000, -- SIGTERM, then SIGKILL after this long (dsh stopGraceMs; SPEC §3.6 part five)
		widget = true, -- running-jobs line above the input box
		view_tail_bytes = 64 * 1024, -- /jobs output view: the last this many bytes
		view_refresh_ms = 500, -- /jobs output view refresh while open
	},
	apply = function(ctx, cfg)
		-- structural submodules (plugins/lua/jobs/), loaded here in dependency order
		local D = { ctx = ctx, cfg = cfg }
		D.format = require("jobs.format")
		D.notify = require("jobs.notify")(D)
		D.registry = require("jobs.registry")(D)
		require("jobs.tools")(D)
		require("jobs.view")(D)
	end,
}
