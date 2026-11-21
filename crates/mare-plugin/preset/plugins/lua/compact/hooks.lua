-- compact.hooks: model admission, auto-compaction transform, UI progress and /compact;
-- part of the `compact` plugin (plugins/compact.lua).
local M = {}

local function setup_model_admission(ctx, S, metrics, run_compact)
	-- Admission precedes changes to the model, pinned parameters and saved defaults.
	ctx:on("llm/model-changing", function(ev)
		-- refusals are expected outcomes: ev.refuse makes them the declared llm.model_unavailable
		-- (a dispatch without it, such as a resume, raises them as they are)
		local refuse = ev.refuse or function(message)
			error(message, 0)
		end
		-- The loaded context already belongs to the restored model. An explicit override
		-- is admitted separately, after restoring that model as the summarization source.
		if ev.restoring then
			return
		end
		if S.busy or S.target_model then
			refuse("cannot switch models while compacting")
		end
		if not ev.source_unknown and (not ev.previous or ev.previous.ref == ev.model.ref) then
			return
		end
		local b, err = metrics.budgets(ev.model)
		if not b then
			metrics.check_model(ev.model)
			refuse(tostring(err))
		end
		-- An explicit auto threshold cannot waive the target request pressure budget.
		b.limit = math.min(b.limit, b.pressure)
		local ag = ctx.agent --[[@as mare.AgentSpi]]
		if metrics.estimate(ag:messages()) + metrics.overhead(ev.model, true) < b.limit then
			return
		end
		if ev.source_unknown then
			refuse(
				"Cannot switch to "
					.. ev.model.ref
					.. ": context exceeds the target budget and no source model is recorded; select a larger context window or restore an explicit source model first"
			)
		end
		local original = ag:messages()
		local hash = mare.crypto.sha256(mare.json.encode(original))
		local cleanup <close> = setmetatable({}, {
			__close = function()
				if S.token then
					S.token:cancel()
				end
				S.target_model, S.target_limit, S.transaction, S.token, S.busy = nil, nil, nil, nil, false
				S.released()
			end,
		})
		S.target_model, S.target_limit = ev.model, b.limit
		S.transaction = {
			messages = table.copy(original),
			original = table.copy(original),
			hash = hash,
			origins = {},
			projections = {},
			model = { ref = ev.model.ref, effort = ev.effort },
			target_model = ev.model,
		}
		local called, res = pcall(run_compact, nil, { reason = "model_switch" })
		local ok = called and type(res) == "table" and (res.status == "compacted" or res.status == "unchanged")
		local why = nil
		if called and ok and metrics.estimate(S.transaction.messages) + metrics.overhead(ev.model, true) >= b.limit then
			ok, why = false, "the context is still above the target model threshold"
		elseif not called then
			-- compaction reporting `not_compacted` is an expected refusal and says why; compaction
			-- raising an unexpected internal error goes on as it is (outside callers see `internal`)
			if type(res) == "table" and res.code == "compact.not_compacted" then
				why = res.message
			else
				error(res, 0)
			end
		elseif not ok then
			why = "nothing to compact"
		end
		if not ok then
			refuse(
				"Cannot switch to "
					.. ev.model.ref
					.. ": context compaction failed: "
					.. tostring(why)
					.. ". The previous model is preserved; retry or select a larger context window."
			)
		end
		local tx = S.transaction
		assert(ev.stage, "model admission requires a staged commit")
		ev.stage(function(publish)
			S.transaction = tx
			local tx_cleanup <close> = setmetatable({}, {
				__close = function()
					S.transaction = nil
				end,
			})
			assert(tx.commit, "model admission did not prepare a context commit")
			tx.commit(publish)
		end)
	end, { timeout_ms = false })
end

local function setup_auto_compaction(ctx, cfg, S, metrics, run_compact)
	-- after a failed auto-compaction, wait before trying again (doubling backoff)
	local fail_backoff, retry_at = nil, 0

	local function reset_compaction_guard()
		S.last_compacted = nil
		S.stalled = false
		fail_backoff, retry_at = nil, 0
	end

	-- before each request (and so after each batch of tool results): compact when over the
	-- threshold; a status hint when within 10% of it (Kimi contextBudgetReminder). A waterfall
	-- step in the around form (`next` passes the messages on); prepended, so it runs before the
	-- other listeners and they see the compacted context.
	ctx:on("context/transform", function(data, ev)
		local msgs = type(data) == "table" and data.messages or {}
		local model = type(data) == "table" and data.model or nil
		if cfg.auto and model and model.context_window then
			local limit = metrics.threshold(model)
			local used = metrics.measure(msgs)
			if S.stalled and limit and used <= limit * 0.9 then
				reset_compaction_guard()
			end
			if
				limit
				and used > limit
				and not S.stalled
				and (not S.last_compacted or metrics.estimate(msgs) + metrics.overhead(model) > S.last_compacted)
				and mare.task.clock() >= retry_at
			then
				local called, res = pcall(run_compact, nil, { reason = "auto" })
				if called and type(res) == "table" and (res.status == "compacted" or res.status == "unchanged") then
					fail_backoff, retry_at = nil, 0
					msgs = table.copy((ctx.agent --[[@as mare.AgentSpi]]):messages())
					data = { messages = msgs, model = model }
					S.last_compacted = metrics.estimate(msgs) + metrics.overhead(model)
				else
					fail_backoff =
						math.min((fail_backoff or cfg.failure_backoff_ms / 2) * 2, cfg.failure_backoff_max_ms)
					retry_at = mare.task.clock() + fail_backoff
				end
			elseif limit and used > limit * 0.9 and not S.warned_near then
				S.warned_near = true
				ctx.bus:emit("compact/approaching", { tokens = used, threshold = limit })
				if mare.ui.connected() then
					ui.notify("Context is nearly full — it will be compacted soon", "info")
				end
			end
		end
		-- Old tool outputs are NOT rewritten per request: that would change the request prefix
		-- and defeat prompt caching (SPEC §5.5); they shrink only in a compaction stage.
		return ev.next(data)
	end, { prepend = true })

	ctx:on("session/new", function()
		S.warned_near = false
		S.version = S.version + 1
		reset_compaction_guard()
	end)
	ctx:on("session/loaded", reset_compaction_guard)
	ctx:on("llm/model-changed", function(ev)
		if not (type(ev) == "table" and ev.params_only) then
			reset_compaction_guard()
		end
	end)
	ctx:on("compact/overflow", function(req)
		local called, res = pcall(run_compact, nil, {
			cancel = req and req.cancel,
			reason = "overflow",
		})
		return { handled = true, succeeded = called, res = res }
	end)

	ctx:on("compact/completed", function(ev)
		if ev.reason ~= "auto" and ev.status == "completed" then
			reset_compaction_guard()
			S.last_compacted = metrics.estimate((ctx.agent --[[@as mare.AgentSpi]]):messages()) + metrics.overhead()
		end
	end)
end

local function setup_ui_and_command(ctx, S, metrics, compact)
	ctx:on("compact/started", function()
		if mare.ui.connected() then
			mare.ui.working("Compacting conversation")
		end
	end)
	ctx:on("compact/completed", function(ev)
		if not mare.ui.connected() then
			return
		end
		if ev.cancelled then
			-- the user's own cancel: a quiet line, never an error popup (SPEC §6.8.1 row 9)
			ui.notify("Compaction cancelled", "info")
			return
		end
		if ev.error then
			if ev.changed then
				ui.notify("Compaction incomplete: " .. ev.error, "warning")
			else
				ui.notify("Compaction failed: " .. ev.error, "error")
			end
			return
		end
		local id = mare.ui.push("info", {
			node = ui.Line({
				ui.Span("◆ "):hl("MareMark"),
				ui.Span(
					("Compacted conversation (%dk → %dk tokens)"):format(
						ev.tokens_before // 1000,
						ev.tokens_after // 1000
					)
				):hl("MareMuted"),
			}),
			expanded = ev.summary and ui.Markdown(ev.summary) or nil,
		})
		mare.ui.finish(id)
	end)

	-- Esc / Ctrl+C stop a running compaction (SPEC §6.8.1 row 9; Kimi cancelCompaction). The
	-- press is taken: it doesn't also interrupt the agent or count toward the double-Esc /undo
	-- picker. A step of ui's ordered interrupt chain, registered while the ui service is up.
	ctx:inject({ "ui" }, function(sub)
		sub.ui:handler("interrupt", "compact", { order = 20 }, function()
			if S.token and not S.token:is_cancelled() then
				compact.cancel(compact, ctx)
				return true
			end
			return false
		end)
	end)

	-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
	ctx:inject({ "commands" }, function(ctx)
		-- /context is the context plugin's (its own report view); compaction only provides
		-- measure({ by_source = true }) for it
		ctx.commands:register("compact", {
			description = "Compact the conversation (/compact [focus])",
			availability = "idle",
			run = function(args)
				if ctx.agent:activity().busy then
					ui.notify("Wait for the current run to finish", "warning")
					return false, "Wait for the current run to finish"
				end
				local session = S.svc.session
				local owner = session and session.info and session:info().id or nil
				ctx:spawn(function()
					if
						owner
						and (not session or session:info().id ~= owner or (session.switching and session:switching()))
					then
						return
					end
					local ok, res = pcall(compact.run, compact, ctx, args)
					if not ok then
						local kind = type(res) == "table" and res.data and res.data.kind or nil
						if kind ~= "cancelled" then
							local msg = type(res) == "table" and res.message or res
							ui.notify("Compaction skipped: " .. tostring(msg), "warning")
						end
					elseif type(res) == "table" and res.status == "nothing_to_compact" then
						ui.notify("Compaction skipped: nothing to compact", "warning")
					end
					mare.ui.working(nil)
				end)
			end,
		})
	end)

	-- the configured model at startup: a budget that doesn't work is reported right away
	ctx:spawn(function()
		local okm, m = pcall(ctx.llm.current, ctx.llm)
		if okm and m then
			metrics.check_model(m)
		end
	end)
end

function M.setup(ctx, cfg, S, metrics, compact, run_compact)
	setup_model_admission(ctx, S, metrics, run_compact)
	setup_auto_compaction(ctx, cfg, S, metrics, run_compact)
	setup_ui_and_command(ctx, S, metrics, compact)
end

return M
