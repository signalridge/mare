-- compact.hooks: model admission, auto-compaction transform, UI progress and /compact;
-- part of the `compact` plugin (plugins/compact.lua).
local T = mare.i18n.bind("compact")
local M = {}

local function make_model_admission(ctx, S, metrics, run_compact)
	-- Admission precedes changes to the model, pinned parameters and saved defaults.
	return function(ev)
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
		local ag = ctx.agent
		local msgs = ag:messages()
		local incompatible_remote = false
		for _, m in ipairs(msgs) do
			local raw = m --[[@as table]]
			if raw.compaction and type(raw.remote) == "table" then
				if raw.remote.provider_id ~= ev.model.provider or raw.remote.model_id ~= ev.model.id then
					incompatible_remote = true
					break
				end
			end
		end
		if not incompatible_remote and metrics.estimate(msgs) + metrics.overhead(ev.model, true) < b.limit then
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
	end
end

---@param ctx mare.Ctx
local function make_prepare_request(ctx, cfg, S, metrics, run_compact, start_background, run_manual_with_notices)
	-- Only the prepared request can account for additions made by request/build and tool binding.
	---@param req mare.LlmRequest
	---@param history mare.Message[]
	return function(req, history)
		local msgs, model = req.messages, req.model
		if S.busy then
			return { messages = msgs, compacted = false }
		end
		local function record_pending(tokens)
			if not model then
				return
			end
			local tools_svc = S.svc.tools or ctx:get("tools")
			S.pending_request = {
				tokens = tokens,
				model = model.ref,
				version = S.version,
				overhead_epoch = S.overhead_epoch,
				tools_rev = tools_svc and tools_svc.revision and tools_svc:revision() or 0,
			}
		end
		local function map_history_into_request()
			local lib = require("mare_lib")
			local repair_tool_order = require("mare_lib.repair_tool_order")
			local current = ctx.agent:messages()
			local same = lib.equal_messages(repair_tool_order(current), history)
			local start = same and lib.find_history(msgs, history) or nil
			return lib, repair_tool_order, start
		end
		local reserved = req.params_overlay and req.params_overlay.reserved or req.max_tokens
		local function make_prepared(budget, local_used, breakdown)
			return function()
				return {
					model = model,
					budget = budget,
					overhead = local_used - metrics.estimate(history),
					breakdown = breakdown,
					system = req.system,
					tools = req.tools,
					history = require("mare_lib").copy_deep(history),
				}
			end
		end
		if S.pending_manual then
			local pending = S.clear_pending_manual()
			local budget = model and metrics.budgets(model, reserved) or nil
			local local_used, breakdown = metrics.request_tokens(req)
			local lib, repair_tool_order, start = map_history_into_request()
			if not start then
				ctx.bus:emit("host/notice", {
					level = "warning",
					text = T(
						"Queued compaction skipped: the prepared request cannot be mapped uniquely to the current history"
					),
				})
				record_pending(local_used)
				return { messages = msgs, compacted = false }
			end
			local prepared_cleanup
			if budget then
				S.prepared = make_prepared(budget, local_used, breakdown)()
				prepared_cleanup = setmetatable({}, {
					__close = function()
						S.prepared = nil
					end,
				})
			end
			local _guard <close> = prepared_cleanup
			local version = S.version
			local called, res = run_manual_with_notices(function()
				return run_compact(pending.focus, {
					reason = "manual",
					in_turn = true,
					cancel = req.cancel,
				})
			end)
			local after_canonical = repair_tool_order(ctx.agent:messages())
			local changed = S.version ~= version
				or (
					called
					and type(res) == "table"
					and res.status == "compacted"
					and not lib.equal_messages(after_canonical, history)
				)
			if changed then
				msgs = lib.replace_history(msgs, start, #history, after_canonical)
			end
			if called and type(res) == "table" and (res.status == "compacted" or res.status == "unchanged") then
				if S.prepared then
					S.last_compacted = metrics.estimate(ctx.agent:messages()) + S.prepared.overhead
				end
			end
			local pending_tokens = local_used
			if changed then
				pending_tokens = metrics.request_tokens({
					system = req.system,
					tools = req.tools,
					output_schema = req.output_schema,
					messages = msgs,
				})
			end
			record_pending(pending_tokens)
			return { messages = msgs, compacted = changed }
		end
		if cfg.auto and model then
			local budget, err = metrics.budgets(model, reserved)
			if not budget then
				error(err, 0)
			end
			local limit = budget.limit
			local local_used, breakdown = metrics.request_tokens(req)
			S.last_request = {
				model_ref = model.ref,
				system = req.system,
				tools = req.tools,
				output_schema = req.output_schema,
				reserved = reserved,
			}
			local used = local_used
			local usage_valid, measured = metrics.usage_valid(model)
			if usage_valid and type(S.local_at_usage) == "number" then
				used = math.max(used, measured + (local_used - S.local_at_usage))
			end
			local prepared = make_prepared(budget, local_used, breakdown)
			if (S.stalled or S.length_cap_key) and limit and used <= limit * 0.9 then
				S.reset_compaction_guard()
			end
			if
				limit
				and used > limit
				and not S.stalled
				and (not S.last_compacted or local_used > S.last_compacted)
				and mare.task.clock() >= (S.retry_at or 0)
			then
				local lib, repair_tool_order, start = map_history_into_request()
				if not start then
					ctx.bus:emit("host/notice", {
						level = "warning",
						text = T(
							"Automatic compaction skipped: the prepared request cannot be mapped uniquely to the current history"
						),
					})
					record_pending(local_used)
					return { messages = msgs, compacted = false }
				end
				S.prepared = prepared()
				local cleanup <close> = setmetatable({}, {
					__close = function()
						S.prepared = nil
					end,
				})
				local version = S.version
				local called, res = pcall(run_compact, nil, { reason = "auto", cancel = req.cancel })
				local after = ctx.agent:messages()
				local after_canonical = repair_tool_order(after)
				local changed = S.version ~= version
					or (
						called
						and type(res) == "table"
						and res.status == "compacted"
						and not lib.equal_messages(after_canonical, history)
					)
				if changed then
					msgs = lib.replace_history(msgs, start, #history, after_canonical)
				end
				local res_kind = not called and type(res) == "table" and type(res.data) == "table" and res.data.kind
					or nil
				local keep_cap = S.prepared and S.prepared.keep_length_cap
				if S.prepared then
					S.prepared.keep_length_cap = nil
				end
				if called and type(res) == "table" and (res.status == "compacted" or res.status == "unchanged") then
					S.fail_backoff, S.retry_at, S.length_cap_key = nil, 0, nil
					S.last_compacted = metrics.estimate(ctx.agent:messages()) + S.prepared.overhead
				elseif res_kind == "length" then
					S.length_cap_key = S.prepared.length_cap_record
					S.fail_backoff, S.retry_at = nil, 0
					local msg = type(res) == "table" and res.message or "summary hit the token cap and is incomplete"
					ctx.bus:emit("host/notice", {
						level = "warning",
						text = T("Automatic compaction paused: {msg}", { msg = tostring(msg) }),
					})
				elseif res_kind == "length_suppressed" then
					S.fail_backoff, S.retry_at = nil, 0
				else
					if not keep_cap then
						S.length_cap_key = nil
					end
					S.fail_backoff =
						math.min((S.fail_backoff or cfg.failure_backoff_ms / 2) * 2, cfg.failure_backoff_max_ms)
					S.retry_at = mare.task.clock() + S.fail_backoff
				end
				local pending_tokens = local_used
				if changed then
					pending_tokens = metrics.request_tokens({
						system = req.system,
						tools = req.tools,
						output_schema = req.output_schema,
						messages = msgs,
					})
				end
				record_pending(pending_tokens)
				return { messages = msgs, compacted = changed }
			elseif limit and used > limit * 0.9 and not S.warned_near then
				S.warned_near = true
				ctx.bus:emit("compact/approaching", { tokens = used, threshold = limit })
				if mare.ui.connected() then
					ui.notify(T("Context is nearly full — it will be compacted soon"), "info")
				end
			end
			record_pending(local_used)
			-- speculative work: its failure must not fail the request
			local ok, err = pcall(start_background, req, used, limit, prepared)
			if not ok then
				mare.log("warn", "background summary not started: " .. tostring(err))
			end
		end
		return { messages = msgs, compacted = false }
	end
end

function M.create(ctx, cfg, S, metrics, compact, run_compact, start_background)
	local on_model_changing = make_model_admission(ctx, S, metrics, run_compact)

	local function on_overflow(req)
		local called, res = pcall(run_compact, nil, {
			cancel = req and req.cancel,
			reason = "overflow",
		})
		return { handled = true, succeeded = called, res = res }
	end

	local manual_cmd_depth = 0
	local deferred_cmd_error = nil
	local deferred_cmd_notified = false

	local function run_manual_with_notices(fn)
		local prev_err, prev_notified = deferred_cmd_error, deferred_cmd_notified
		deferred_cmd_error, deferred_cmd_notified = nil, false
		manual_cmd_depth = manual_cmd_depth + 1
		local ok, res = pcall(fn)
		manual_cmd_depth = manual_cmd_depth - 1
		local pending_err, already_notified = deferred_cmd_error, deferred_cmd_notified
		deferred_cmd_error, deferred_cmd_notified = prev_err, prev_notified
		if mare.ui.connected() then
			if not ok then
				local kind = type(res) == "table" and res.data and res.data.kind or nil
				if kind ~= "cancelled" and not already_notified then
					if pending_err then
						ui.notify(T("Compaction failed: {err}", { err = pending_err }), "error")
					else
						local msg = type(res) == "table" and res.message or res
						ui.notify(T("Compaction skipped: {err}", { err = tostring(msg) }), "warning")
					end
				end
			elseif type(res) == "table" and res.status == "nothing_to_compact" then
				ui.notify(T("Compaction skipped: nothing to compact"), "warning")
			elseif pending_err and not already_notified then
				ui.notify(T("Compaction failed: {err}", { err = pending_err }), "error")
			end
		end
		return ok, res
	end

	local prepare_request =
		make_prepare_request(ctx, cfg, S, metrics, run_compact, start_background, run_manual_with_notices)

	local function on_completed(ev)
		if ev.reason ~= "auto" and ev.status == "completed" then
			S.reset_compaction_guard()
			S.last_compacted = metrics.estimate(ctx.agent:messages()) + metrics.overhead()
		end
		local suppressed = S.prepared and S.prepared.length_suppressed or false
		if S.prepared then
			S.prepared.length_suppressed = nil
		end
		if not mare.ui.connected() then
			return
		end
		mare.ui.working(nil)
		if ev.cancelled then
			-- the user's own cancel: a quiet line, never an error popup
			ui.notify(T("Compaction cancelled"), "info")
			return
		end
		if ev.error then
			local msg = require("mare_lib").error_message(ev.error) or tostring(ev.error)
			if ev.changed then
				ui.notify(T("Compaction incomplete: {err}", { err = msg }), "warning")
				if manual_cmd_depth > 0 then
					deferred_cmd_notified = true
				end
			elseif manual_cmd_depth > 0 then
				if not suppressed then
					deferred_cmd_error = msg
				else
					deferred_cmd_notified = true
				end
			elseif not suppressed then
				ui.notify(T("Compaction failed: {err}", { err = msg }), "error")
			end
			return
		end
		local function fmt_tok(n)
			if n >= 1000 then
				return ("%dk"):format(n // 1000)
			end
			return tostring(n)
		end
		local before_str = ev.tokens_before_measured and fmt_tok(ev.tokens_before) or ("~" .. fmt_tok(ev.tokens_before))
		local after_str = ev.tokens_after_measured and fmt_tok(ev.tokens_after) or ("~" .. fmt_tok(ev.tokens_after))
		local id = mare.ui.push("info", {
			node = ui.Line({
				ui.Span("◆ "):hl("MareMark"),
				ui.Span(T("Compacted conversation ({before} → {after} tokens, incl. system/tools)", {
					before = before_str,
					after = after_str,
				})):hl("MareMuted"),
			}),
			expanded = ev.summary and ui.Markdown(ev.summary) or nil,
		})
		mare.ui.finish(id)
	end

	local function run_command(args)
		local raw = type(args) == "string" and args:match("^%s*(.-)%s*$") or ""
		if raw == "--cancel" then
			if S.pending_manual then
				S.clear_pending_manual()
				if mare.ui.connected() then
					ui.notify(T("Queued compaction removed"), "info")
				end
				return true, T("Queued compaction removed")
			end
			if mare.ui.connected() then
				ui.notify(T("No queued compaction"), "info")
			end
			return true, T("No queued compaction")
		end
		local focus = raw ~= "" and raw or nil
		if S.busy then
			if mare.ui.connected() then
				ui.notify(T("Compaction already running"), "warning")
			end
			return false, "already compacting"
		end
		if ctx.agent:activity().busy then
			S.queue_pending_manual(focus)
			return { status = "queued", focus = focus }
		end
		-- If a previous turn ended while S.busy was set, clear the leftover queued request so it
		-- cannot run a second time on the next turn.
		if S.pending_manual then
			S.clear_pending_manual()
		end
		local session = S.svc.session
		local owner = session and session.info and session:info().session_id or nil
		ctx:spawn(function()
			if
				owner
				and (not session or session:info().session_id ~= owner or (session.switching and session:switching()))
			then
				return
			end
			run_manual_with_notices(function()
				return compact.run(compact, ctx, focus)
			end)
			if mare.ui.connected() then
				mare.ui.working(nil)
			end
		end)
	end

	local function run_queued(focus, claim)
		run_manual_with_notices(function()
			return run_compact(focus, {
				reason = "manual",
				in_turn = true,
				claimed = claim,
			})
		end)
		if mare.ui.connected() then
			mare.ui.working(nil)
		end
	end

	local function on_turn_completed()
		local last = S.last_request
		if
			not (cfg.auto and cfg.background and last)
			or S.busy
			or S.stalled
			or mare.task.clock() < (S.retry_at or 0)
			or mare.mode == "print"
			or mare.mode == "json"
			or mare.mode == "child"
		then
			return
		end
		local model = ctx.llm:current()
		if not model or model.ref ~= last.model_ref then
			return
		end
		local history = require("mare_lib.repair_tool_order")(ctx.agent:messages())
		if #history == 0 then
			return
		end
		local budget = metrics.budgets(model, last.reserved)
		if not budget then
			return
		end
		local req = {
			model = model,
			system = last.system,
			tools = last.tools,
			output_schema = last.output_schema,
			messages = history,
			params_overlay = last.reserved and { reserved = last.reserved } or nil,
		}
		local ok_tok, local_used, breakdown = pcall(metrics.request_tokens, req)
		if not ok_tok then
			mare.log("warn", "background summary not started: " .. tostring(local_used))
			return
		end
		local used = local_used
		local usage_valid, measured = metrics.usage_valid(model)
		if usage_valid and type(S.local_at_usage) == "number" then
			used = math.max(used, measured + (local_used - S.local_at_usage))
		end
		local function prepared()
			return {
				model = model,
				budget = budget,
				overhead = local_used - metrics.estimate(history),
				breakdown = breakdown,
				system = last.system,
				tools = last.tools,
				history = require("mare_lib").copy_deep(history),
			}
		end
		-- speculative work: its failure must not fail the turn
		local ok, err = pcall(start_background, req, used, budget.limit, prepared, { allow_over = true })
		if not ok then
			mare.log("warn", "background summary not started: " .. tostring(err))
		end
	end

	return {
		on_model_changing = on_model_changing,
		prepare_request = prepare_request,
		on_turn_completed = on_turn_completed,
		on_overflow = on_overflow,
		on_completed = on_completed,
		run_command = run_command,
		run_queued = run_queued,
	}
end

return M
