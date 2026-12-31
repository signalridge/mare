-- agent: the agent loop. Builds requests, calls the model, dispatches tool calls, handles the
-- steer queue (inject while running) and follow-up queue (run after the current prompt), abort.
--
-- Events (emit): turn/started {turn_id, trigger, input_item_ids?, text?, source?},
--   step/started {turn_id, step_id, turn, model?, attempt?},
--   step/completed {turn_id, step_id, status, stop_reason?, usage?, error?, kind?, will_retry?, attempt?, max_attempts?, delay_ms?, reset?},
--   item/started {turn_id?, item_id, step_id?, item},
--   item/delta {turn_id, item_id, kind, delta, offset, tool_call_id?, partial?, event?},
--   item/completed {turn_id?, item_id, status, item?, item_omitted?},
--   queue/changed {items, action?},
--   turn/completed {turn_id, status, termination_reason?, cancellation_cause?, text?, structured?, usage?, error?, error_kind?, not_sent?},
--   host/notice {level, text}
-- Hooks: waterfall input/transform(msg), context/transform(messages), request/build(req),
--   tool/after(result, call); tool/rewrite, policy tool/before and tool/approval run inside
--   the host's tools:execute entry (tools plugin), which this loop calls.
--   info = {side_effect, idempotent, unconfined}. Persistence goes through the `session` SPI
--   (`persist_message`, `record_tool_state`, `record_request`, `record_request_end`,
--   `record_request_aborted`)
--   partial replies are never written piecemeal.

return {
	name = "agent",
	-- in the minimal plugin set
	tags = { "minimal" },
	provide = { "agent" },
	-- `task` gives ctx:spawn, `bus` the mare events,
	-- `policy` its decisions; session, compact and context are read when present (mare_lib.follow)
	inject = { "llm", "tools", "kernel", "task", "bus", "policy" },
	config_schema = {
		max_turns = { type = "integer", min = 0, desc = "Most model turns in one run; unset means no limit." },
		-- concurrency-safe tool calls of one turn run in parallel, at most this many at once
		-- results are committed in the model's order
		max_parallel = {
			type = "integer",
			min = 1,
			default = 10,
			desc = "Concurrency-safe tool calls of one turn run in parallel, at most this many at once.",
		},
		max_overflow_compactions = {
			type = "integer",
			min = 0,
			default = 3,
			desc = "Consecutive context overflow, compact, retry rounds.",
		},
		max_image_wire_bytes = {
			type = "integer",
			min = 0,
			default = 20 * 1024 * 1024,
			desc = "Maximum estimated inline media bytes (images, audio, video) before dropping older clips and offloading images; 0 turns off this size check.",
		},
	},
	apply = function(ctx, cfg)
		if mare.exec.current() then
			error("agent cannot initialize inside a tool context", 0)
		end
		local A = {
			messages = {},
			steer = mare.json.array(),
			follow = mare.json.array(),
			notes = {}, -- notifications (e.g. finished background jobs) for the next step
			next_turn = {}, -- custom messages queued for the next turn
			pending_custom = {}, -- custom messages deferred until the active turn ends
			busy = false,
			token = nil,
			run_id = 0,
			session_seq = 0,
			-- call id -> {state, side_effect, idempotent} (this run, or restored on resume)
			tool_states = {},
			-- persistence fault: set when a session write failed; pure
			-- conversation goes on, every tool call stops; cleared only once `pending` (the records
			-- that failed, in order) has been re-written durably
			persist_error = nil,
			pending = {},
			persist_inflight = 0,
			-- a request a resume found without a reply: {id, attempt} — the next model request
			-- reuses its id (crash count accumulates) and continues its attempt count
			resume_request = nil,
		}

		local lib = require("mare_lib")
		local D = { ctx = ctx, cfg = cfg, A = A, disposed = false }
		-- Private turn dispatcher started at apply() time (outside any tool exec_ctx): every
		-- turn started by agent runs with no caller exec_ctx and under the agent plugin's own
		-- owner, while remaining attached to the agent fiber so reload/dispose aborts it.
		local turn_tx, turn_rx = mare.task.channel()
		local dispatcher_closed = false
		ctx:effect(function()
			return function()
				dispatcher_closed = true
				turn_rx:close()
			end
		end, "agent turn dispatcher")
		ctx:spawn(function()
			while not dispatcher_closed do
				local fn = turn_rx:recv()
				if not fn or dispatcher_closed then
					break
				end
				local ok, err = pcall(ctx.spawn, ctx, fn)
				if not ok then
					mare.log("warn", "agent turn could not start: " .. tostring(err))
				end
			end
		end)
		D.spawn_turn = function(fn)
			if dispatcher_closed or D.disposed then
				return false
			end
			return turn_tx:send(fn)
		end
		-- optional services read on each call
		D.follow = {
			session = lib.follow(ctx, "session"),
			compact = lib.follow(ctx, "compact"),
			context = lib.follow(ctx, "context"),
			subagent = lib.follow(ctx, "subagent"),
			spill = lib.follow(ctx, "spill"),
		}
		-- cold structural submodules (plugins/lua/agent/): none registers anything when loaded, so
		-- each loads the first time its field on D is read (the first prompt, queue edit or step
		-- registration) instead of during startup
		local function cold(loader)
			local _, proxy = lib.lazy_group({}, {}, loader)
			return proxy
		end
		D.persist = cold(function()
			return require("agent.persist")(D)
		end)
		D.tool_exec = cold(function()
			return require("agent.tool_exec")(D)
		end)
		D.inputs = cold(function()
			return require("agent.inputs")(D)
		end)
		D.steps = cold(function()
			return require("agent.step")(D)
		end)
		D.loop = cold(function()
			return require("agent.loop")(D)
		end)
		if mare.mode ~= "child" and mare.args and mare.args.agent then
			ctx.policy:voter("request/ready", function()
				if not D.follow.subagent() then
					return { decision = "deny", reason = "--agent requires the subagent type registry" }
				end
			end)
		end
		-- activity subscribes to turn and item events when loaded, so it stays eager
		D.activity = require("agent.activity")(D)
		require("agent.service")(D)
	end,
}
