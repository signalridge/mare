-- agent: the agent loop. Builds requests, calls the model, dispatches tool calls, handles the
-- steer queue (inject while running) and follow-up queue (run after the current prompt), abort.
--
-- Events (emit): agent/start {text?, images?, image_markers?, source?, continue?, notification?, turn_id},
--   agent/message {message}, agent/stream {event}, agent/turn-start {turn},
--   agent/tool-start {call, info}, agent/tool-update {call, partial?}, agent/tool-end {call, result},
--   agent/turn-end {message, results, usage?},
--   agent/end {text, messages, usage, error?, error_kind?, termination_reason, not_sent?, turn_id?}, agent/error {error},
--   agent/request-error {error, kind} (dsh), agent/notice {level, text}
--   agent/steer {text} (the user interjected while the agent was busy)
--   agent/queue {steer, follow} (queued inputs changed; the session persists them, dsh inbox)
-- Hooks: waterfall input/transform(msg), context/transform(messages), request/build(req),
--   tool/after(result, call); tool/rewrite, policy tool/before and tool/approval run inside
--   the host's tools:execute entry (tools plugin), which this loop calls
--   (SPEC §3.6: every listener votes, deny > ask > allow, failures deny);
--   info = {side_effect, idempotent, unconfined}. bail agent/persist {message} and
--   agent/tool-state {call_id, name, state = "prepared"|"started"|"completed", side_effect,
--   idempotent} -> true | {error} (the session stores them).
--   bail agent/request {request_id, attempt} before every model request (the request marker,
--   SPEC §3.6 part four), agent/request-end {request_id} when it ended without a reply message,
--   agent/request-aborted {request_id, attempt} when a resume finds a request that never got a
--   reply. Only markers are stored — streamed partial replies are never written piecemeal.

return {
	name = "agent",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	provide = { "agent" },
	-- a native Cordis plugin (CK-3, §14): `task` gives ctx:spawn, `bus` the mare events (§14.12 ①),
	-- `policy` its decisions; session, compact and context are read when present (mare_lib.follow)
	cordis = true,
	inject = { "llm", "tools", "kernel", "task", "bus", "policy" },
	config_schema = {
		max_turns = { type = "integer", default = 200, desc = "Most model turns in one run." },
		-- concurrency-safe tool calls of one turn run in parallel, at most this many at once
		-- (dsh tool-executor-native maxParallel); results are committed in the model's order
		max_parallel = {
			type = "integer",
			default = 10,
			desc = "Concurrency-safe tool calls of one turn run in parallel, at most this many at once.",
		},
		max_overflow_compactions = {
			type = "integer",
			default = 3,
			desc = "Consecutive context overflow, compact, retry rounds (Kimi).",
		},
		-- a request interrupted by a crash is retried on resume (SPEC §3.6 part four, pi durable):
		-- attempts shared with network retries, backoff from 2 s doubling to 60 s
		request_retries = {
			type = "integer",
			default = 3,
			desc = "Attempts for a request interrupted by a crash, shared with network retries.",
		},
		request_retry_base_ms = { type = "integer", default = 2000, desc = "First backoff of a request retry." },
		request_retry_max_ms = { type = "integer", default = 60000, desc = "Largest backoff of a request retry." },
	},
	apply = function(ctx, cfg)
		local A = {
			messages = {},
			steer = {},
			follow = {},
			notes = {}, -- notifications (e.g. finished background jobs) for the next step
			next_turn = {}, -- custom messages queued for the next turn
			pending_custom = {}, -- custom messages deferred until the active turn ends
			busy = false,
			token = nil,
			run_id = 0,
			-- call id -> {state, side_effect, idempotent} (this run, or restored on resume)
			tool_states = {},
			-- persistence fault (SPEC §3.6 part 4): set when a session write failed; pure
			-- conversation goes on, every tool call stops; cleared only once `pending` (the records
			-- that failed, in order) has been re-written durably
			persist_error = nil,
			pending = {},
			persist_inflight = 0,
			-- a request a resume found without a reply: {id, attempt} — the next model request
			-- reuses its id (crash count accumulates) and continues its attempt count
			resume_request = nil,
		}

		-- structural submodules (plugins/lua/agent/), loaded here in dependency order
		local D = { ctx = ctx, cfg = cfg, A = A }
		-- optional services read on each call (SPEC 3.2, ck2-interface §14.4)
		D.follow = {
			session = require("mare_lib").follow(ctx, "session"),
			compact = require("mare_lib").follow(ctx, "compact"),
			context = require("mare_lib").follow(ctx, "context"),
		}
		D.persist = require("agent.persist")(D)
		D.tool_exec = require("agent.tool_exec")(D)
		D.inputs = require("agent.inputs")(D)
		D.activity = require("agent.activity")(D)
		D.steps = require("agent.step")(D)
		D.loop = require("agent.loop")(D)
		require("agent.service")(D)
	end,
}
