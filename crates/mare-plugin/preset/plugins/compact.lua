-- compact: staged context compaction (SPEC §5.5.1). Measure first, avoid model calls when
-- possible, never replace what wasn't summarized, the original always stays in the session log.
--
-- Translated from pi (packages/coding-agent/src/core/compaction, MIT; prompts verbatim), Codex
-- (core/src/compact.rs, compact_remote.rs, context_manager/history.rs; Apache-2.0), DeepSeek
-- Harness (packages/compaction/*, MIT) and Kimi Code (agent-core-v2 fullCompaction, MIT) — see
-- THIRD_PARTY_NOTICES.md.
--
-- Threshold (dsh compaction-basic config.ts): min(0.8 × window, window − output reserve −
-- headroom_tokens); a model whose message or pressure budget is ≤ 0 is a configuration error.
--
-- Stages (in `stages` order; re-measured after each, stop once below the threshold — dsh
-- prune-then-remeasure):
--   prune    old tool outputs → head + tail + where the original is (dsh tool-result-pruner,
--            oh-my-pi pruneToolOutputs); persisted on its own, never undone
--   offload  older images → attachment files referenced by path (Kimi mediaProjection, dsh
--            image-offload); persisted on its own, never undone
--   remote   provider-side compaction (OpenAI /responses/compact, Codex compact_remote.rs)
--   local    structured summary, incremental (pi): previous summary + newer messages merged
--            with the UPDATE prompt, so the input is bounded. A request that is still too long
--            drops the oldest protocol units (a tool call with its results, Codex history.rs);
--            the previous summary is never dropped; what was dropped is recorded and said.
-- A summary stage is one atomic replacement: summarized, checked, persisted, then swapped in —
-- otherwise nothing changes.
--
-- Reject non-converging summaries before persistence and stop after three failed candidates.
--
-- Two layers (SPEC §3.2.1): this file registers the service, hooks, commands and config and
-- keeps the cheap per-request measuring; the stages, summary requests and the run loop
-- (lua/compact/stages.lua, with prune / offload and their persistence in
-- lua/compact/projection.lua) and the per-source breakdown (lua/compact/context.lua) load on
-- first use.

return {
	name = "compact",
	inject = { "agent", "llm" },
	optional = { "session", "usage", "commands", "context", "tools", "todo" },
	provide = { "compact" },
	config_types = {
		threshold_percent = "number",
		threshold_tokens = "number",
		summary_model = "string",
		summary_max_tokens = "number",
	},
	config = {
		auto = true,
		-- trigger (dsh compaction-basic): min(threshold_ratio × window, window − output reserve −
		-- headroom_tokens); or an explicit percent / token count, also per model:
		-- model_thresholds = { ["openai/gpt-6.1-terra"] = { percent = 80, headroom_tokens = 32768 } }
		threshold_ratio = 0.8,
		headroom_tokens = 65536,
		threshold_percent = nil,
		threshold_tokens = nil,
		model_thresholds = {},
		keep_recent_tokens = 20000, -- recent context kept verbatim after a summary (dsh retain)
		recent_user_tokens = 20000, -- older user messages kept verbatim (Codex / Kimi)
		stages = { "prune", "offload", "remote", "local" },
		-- prune: protect the most recent tokens; only worth it when it saves at least this much
		prune_protect_tokens = 40000,
		prune_min_saving_tokens = 20000,
		-- dsh compaction-tool-result-pruner defaults (code points): outputs over 8192 keep the
		-- first 4096 and the last 1024
		prune_tool_result_chars = 8192,
		prune_head_chars = 4096,
		prune_tail_chars = 1024,
		offload_keep_images = 2, -- the most recent images stay inline
		remote = true, -- the provider-side compaction stage (can also be removed from `stages`)
		summary_model = nil, -- e.g. a cheaper model ref for local summaries
		summary_max_tokens = nil, -- output cap of a summary request; default headroom (dsh)
		failure_backoff_ms = 30000,
		failure_backoff_max_ms = 600000,
		-- dsh scales the retained tail with the model's message budget
		retain_ratio = 0.16,
	},
	apply = function(ctx, cfg)
		-- mutable state shared with the implementation modules (lua/compact/*)
		local S = {
			busy = false,
			---@type mare.Token|nil
			token = nil, -- cancellation for the running stage (Esc / abort)
			version = 0, -- context version: bumped whenever compaction changes the context
			usage_version = -1, -- the version the provider-reported usage belongs to
			warned_near = false,
			last_compacted = nil, -- suppress another auto run until the context grows
			stalled = false, -- circuit open until the context has room or is reset
		}

		-- one token estimate everywhere (SPEC §5.5.1): mare.text.tokens — bytes / 4 for text (Codex
		-- approx_token_count), a constant per inline image instead of its base64 (pi
		-- ESTIMATED_IMAGE_CHARS); /context's breakdown uses the same pieces
		local function tokens(s)
			return mare.text.tokens(s)
		end
		local function msg_tokens(m)
			if m.remote and m.remote.items then
				return tokens(m.remote.items)
			end
			return tokens(m.content or {})
		end
		local function estimate(msgs)
			local n = 0
			for _, m in ipairs(msgs) do
				n = n + msg_tokens(m)
			end
			return n
		end

		--- what every request carries besides the messages: the system prompt and the tool
		--- declarations (Codex history.rs estimate_token_count adds the base instructions). Tool
		--- declarations can change in place, so count the actual definitions on every measurement.
		local function overhead(model, strict)
			if not model then
				local okm, m = pcall(ctx.llm.current, ctx.llm)
				model = okm and m or nil
			end
			model = S.target_model or model
			local system, defs = "", {}
			if ctx.context then
				local ok, sp = pcall(ctx.context.system_prompt, ctx.context, model)
				if not ok and (strict or S.target_model) then
					error(sp)
				end
				system = ok and type(sp) == "string" and sp or ""
			end
			if ctx.tools then
				local ok, d = pcall(ctx.tools.definitions, ctx.tools, model)
				if not ok and (strict or S.target_model) then
					error(d)
				end
				defs = ok and type(d) == "table" and d or {}
			end
			local breakdown = { system = tokens(system), tools = #defs > 0 and tokens(defs) or 0 }
			return breakdown.system + breakdown.tools, breakdown
		end

		--- usage = the larger of the provider-reported usage (only while it belongs to the current
		--- context version) and the local estimate (oh-my-pi): messages plus system prompt and
		--- tool declarations — after a compaction the provider's number is void, and the estimate
		--- alone must not leave those out
		local function measure(msgs)
			local used = estimate(msgs or (S.transaction and S.transaction.messages) or ctx.agent:messages())
				+ overhead()
			if not S.transaction and ctx.usage and S.usage_version == S.version then
				used = math.max(used, ctx.usage:context_tokens() or 0)
			end
			return used
		end
		ctx:on("agent/message", function(ev)
			if ev.message and ev.message.role == "assistant" and ev.message.usage then
				S.usage_version = S.version
			end
		end)
		ctx:on("session/loaded", function(ev)
			-- A CLI override may already have compacted the loaded history. Its old provider
			-- usage must not become current again when session restoration completes.
			S.usage_version = ev and ev.compacted and -1 or S.version
		end)
		local function changed(new, prepared_overhead, notify)
			S.version = S.version + 1 -- older usage is void until a request reports on this context
			if ctx.usage then
				ctx.usage:set_context(estimate(new) + (prepared_overhead or overhead()), { notify = notify ~= false })
			end
		end

		-- Observers run after the durable context/model publication, never inside the guard.
		-- Their failure cannot turn an already committed context into a discarded result.
		local function notify(new)
			local ok, err = pcall(function()
				ctx:emit("agent/messages-replaced", { messages = new })
				if ctx.usage then
					ctx:emit("usage/changed", ctx.usage:totals())
				end
			end)
			if not ok then
				pcall(ctx.log, ctx, "warn", "context committed; observer failed: " .. tostring(err))
			end
		end

		--- budgets(model) -> {limit, window, reserved, message, pressure} | nil, configuration error
		--- (dsh compaction-basic config.ts:172-190)
		local function budgets(model)
			model = model or S.target_model or ctx.llm:current()
			local window = model and model.context_window or 128000
			local name = model and (model.ref or model.id) or "the model"
			local per = model and cfg.model_thresholds and cfg.model_thresholds[model.ref or ""] or {}
			local headroom = per.headroom_tokens or cfg.headroom_tokens
			local reserved = model and model.max_output and math.min(model.max_output, 32000) or 0
			local message = window - reserved
			if message <= 0 then
				return nil,
					("compaction: %s reserves %d output tokens of its %d-token window, leaving no message budget; "):format(
						name,
						reserved,
						window
					) .. "configure a larger context_window or a smaller max_output for it"
			end
			local pressure = message - headroom
			if pressure <= 0 then
				return nil,
					("compaction: %s reserves %d output tokens and %d headroom tokens of its %d-token window, "):format(
						name,
						reserved,
						headroom,
						window
					) .. "leaving no pressure budget; lower compact.headroom_tokens (or the model's), or its max_output"
			end
			local limit
			if per.tokens or cfg.threshold_tokens then
				limit = per.tokens or cfg.threshold_tokens
			elseif per.percent or cfg.threshold_percent then
				limit = math.floor(window * (per.percent or cfg.threshold_percent) / 100)
			else
				limit = math.floor(math.min(window * (per.ratio or cfg.threshold_ratio), pressure))
			end
			return {
				limit = limit,
				window = window,
				reserved = reserved,
				message = message,
				pressure = pressure,
				headroom = headroom,
			}
		end
		local function threshold(model)
			if S.target_model and (not model or model.ref == S.target_model.ref) then
				return S.target_limit
			end
			local b, err = budgets(model)
			return b and b.limit or nil, err
		end

		-- a model whose budgets don't work is a configuration error the moment it is selected
		local function check_model(model)
			local _, err = budgets(model)
			if err then
				ctx:emit("agent/notice", { level = "error", text = err })
				if mare.ui.connected() then
					ui.notify(err, "error")
				end
			end
			return err
		end
		ctx:on_local("llm/model-changed", function(ev)
			check_model(ev and ev.model)
		end)

		-- registry: name → fn(state) -> changed, reason (plugins add or replace stages); the
		-- built-in stages load lua/compact/stages.lua when they first run
		local stages, SUMMARY_STAGES = {}, { remote = true, ["local"] = true }
		local impl
		local function I()
			if not impl then
				impl = require("compact.stages")({
					ctx = ctx,
					cfg = cfg,
					S = S,
					tokens = tokens,
					msg_tokens = msg_tokens,
					estimate = estimate,
					measure = measure,
					overhead = overhead,
					changed = changed,
					notify = notify,
					budgets = budgets,
					threshold = threshold,
					stages = stages,
					SUMMARY_STAGES = SUMMARY_STAGES,
				})
			end
			return impl
		end
		stages.prune = function(st)
			return I().prune(st)
		end
		stages.offload = function(st)
			return I().offload(st)
		end
		stages.remote = function(st)
			return I().remote(st)
		end
		stages["local"] = function(st)
			return I().local_(st)
		end
		-- measure({ by_source = true }) loads lua/compact/context.lua
		local by_source
		local function breakdown_mod()
			if not by_source then
				by_source = require("compact.context")({
					ctx = ctx,
					tokens = tokens,
					msg_tokens = msg_tokens,
					overhead = overhead,
				})
			end
			return by_source
		end

		local compact = {}

		--- register_stage(name, fn, opts?) → plugins add a stage or replace a built-in one;
		--- opts.summary = true makes it count as a summary stage. Order comes from cfg.stages.
		function compact.register_stage(_, caller, name, fn, opts)
			local prevfn = stages[name]
			stages[name] = fn
			if opts and opts.summary then
				SUMMARY_STAGES[name] = true
			end
			if caller and caller.on_dispose then
				caller:on_dispose(function()
					stages[name] = prevfn
				end)
			end
		end
		--- measure(opts?) -> tokens the current context uses (provider-reported or estimated);
		--- measure({ by_source = true }) -> the per-source breakdown {system, instructions, skills,
		--- tools, messages, tool_results, images, total} (lua/compact/context.lua)
		function compact.measure(_, _, opts)
			if type(opts) == "table" and opts.by_source then
				return breakdown_mod().breakdown()
			end
			return measure()
		end

		--- threshold(model?) -> tokens at which auto compaction triggers for `model` (default: the
		--- current one), or nil when auto compaction is off or the model's budgets are invalid
		--- (the status bar warns when usage nears it, SPEC §5.5.1)
		function compact.threshold(_, _, model)
			if not cfg.auto then
				return nil
			end
			return (threshold(model))
		end

		--- offload_images(opts?) -> count | nil, err: the offload stage on its own, for a
		--- provider's image-limit error (SPEC §5.5.1: too many / too large images go through
		--- image offload, then the request is sent again). opts.keep: images left inline
		--- (default offload_keep_images; 0 = all). Persisted like the stage; nothing to offload → 0.
		function compact.offload_images(_, _, opts)
			opts = opts or {}
			if S.busy then
				return nil, "already compacting"
			end
			if not stages.offload then
				return nil, "no offload stage"
			end
			local st = { reason = "image_limit", keep_images = opts.keep }
			local ok, err = stages.offload(st)
			if st.stop then
				return nil, st.stop
			end
			return ok and (st.offloaded or 1) or 0, (not ok) and err or nil
		end

		--- abort(): cancel a running compaction
		function compact.abort(_, _)
			if S.token then
				S.token:cancel()
			end
		end
		--- Optional lifecycle capability for session switching.
		function compact.busy(_, _)
			return S.busy
		end

		--- run(instructions?, opts?) → true | nil, reason
		--- opts: {cancel, reason = "auto"|"overflow"|"manual" (default manual), summarize_only,
		--- messages}; see lua/compact/stages.lua
		function compact.run(_, _, instructions, opts)
			return I().run(instructions, opts)
		end
		ctx:provide("compact", compact)

		-- Admission precedes changes to the model, pinned parameters and saved defaults.
		ctx:on_local("llm/model-changing", function(ev)
			-- The loaded context already belongs to the restored model. An explicit override
			-- is admitted separately, after restoring that model as the summarization source.
			if ev.restoring then
				return
			end
			if S.busy or S.target_model then
				error("cannot switch models while compacting")
			end
			if not ev.source_unknown and (not ev.previous or ev.previous.ref == ev.model.ref) then
				return
			end
			local b, err = budgets(ev.model)
			if not b then
				check_model(ev.model)
				error(err)
			end
			-- An explicit auto threshold cannot waive the target request pressure budget.
			b.limit = math.min(b.limit, b.pressure)
			if estimate(ctx.agent:messages()) + overhead(ev.model, true) < b.limit then
				return
			end
			if ev.source_unknown then
				error(
					"Cannot switch to "
						.. ev.model.ref
						.. ": context exceeds the target budget and no source model is recorded; select a larger context window or restore an explicit source model first"
				)
			end
			local original = ctx.agent:messages()
			local hash = mare.crypto.sha256(mare.json.encode(original))
			local cleanup <close> = setmetatable({}, {
				__close = function()
					if S.token then
						S.token:cancel()
					end
					S.target_model, S.target_limit, S.transaction, S.token, S.busy = nil, nil, nil, nil, false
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
			local called, ok, why = pcall(compact.run, compact, ctx, nil, { reason = "model_switch" })
			if called and ok and estimate(S.transaction.messages) + overhead(ev.model, true) >= b.limit then
				ok, why = nil, "the context is still above the target model threshold"
			end
			if not called or not ok then
				error(
					"Cannot switch to "
						.. ev.model.ref
						.. ": context compaction failed: "
						.. tostring(called and why or ok)
						.. ". The previous model is preserved; retry or select a larger context window."
				)
			end
			local tx = S.transaction
			assert(ev.stage, "model admission requires a staged commit")
			ev.stage(function(publish)
				S.transaction = tx
				local cleanup <close> = setmetatable({}, {
					__close = function()
						S.transaction = nil
					end,
				})
				assert(tx.commit, "model admission did not prepare a context commit")
				tx.commit(publish)
			end)
		end, { timeout_ms = false })

		-- after a failed auto-compaction, wait before trying again (doubling backoff)
		local fail_backoff, retry_at = nil, 0

		local function reset_compaction_guard()
			S.last_compacted = nil
			S.stalled = false
			fail_backoff, retry_at = nil, 0
		end

		-- before each request (and so after each batch of tool results): compact when over the
		-- threshold; a status hint when within 10% of it (Kimi contextBudgetReminder)
		ctx:on("context/transform", function(msgs, model)
			if cfg.auto and model and model.context_window then
				local limit = threshold(model)
				local used = measure(msgs)
				if S.stalled and limit and used <= limit * 0.9 then
					reset_compaction_guard()
				end
				if
					limit
					and used > limit
					and not S.stalled
					and (not S.last_compacted or estimate(msgs) + overhead(model) > S.last_compacted)
					and mare.task.clock() >= retry_at
				then
					local ok = compact.run(compact, ctx, nil, { reason = "auto" })
					if ok then
						fail_backoff, retry_at = nil, 0
						msgs = table.copy(ctx.agent:messages())
						S.last_compacted = estimate(msgs) + overhead(model)
					else
						fail_backoff =
							math.min((fail_backoff or cfg.failure_backoff_ms / 2) * 2, cfg.failure_backoff_max_ms)
						retry_at = mare.task.clock() + fail_backoff
					end
				elseif limit and used > limit * 0.9 and not S.warned_near then
					S.warned_near = true
					ctx:emit("compact/approaching", { tokens = used, threshold = limit })
					if mare.ui.connected() then
						ui.notify("Context is nearly full — it will be compacted soon", "info")
					end
				end
			end
			-- Old tool outputs are NOT rewritten per request: that would change the request prefix
			-- and defeat prompt caching (SPEC §5.5); they shrink only in a compaction stage.
			return msgs
		end, { priority = 10 })

		ctx:on("session/new", function()
			S.warned_near = false
			S.version = S.version + 1
			reset_compaction_guard()
		end)
		ctx:on("session/loaded", reset_compaction_guard)
		ctx:on_local("llm/model-changed", reset_compaction_guard)
		ctx:on("compact/after", function(ev)
			if ev.reason ~= "auto" and ev.ok then
				reset_compaction_guard()
				S.last_compacted = estimate(ctx.agent:messages()) + overhead()
			end
		end)

		ctx:on("compact/start", function()
			if mare.ui.connected() then
				mare.ui.working("Compacting conversation")
			end
		end)
		ctx:on("compact/end", function(ev)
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
		-- press is taken (`handled`): it doesn't also interrupt the agent or count toward the
		-- double-Esc /undo picker. Before the ui plugin's handler (priority -100).
		ctx:on("key/interrupt", function(ev)
			if S.token and not S.token:is_cancelled() then
				compact.abort(compact, ctx)
				if type(ev) == "table" then
					ev.handled = true
				end
			end
		end, { priority = 10 })

		if ctx.commands then
			-- /context is the context plugin's (its own report view); compaction only provides
			-- measure({ by_source = true }) for it
			ctx.commands:register("compact", {
				description = "Compact the conversation (/compact [focus])",
				run = function(args)
					if ctx.agent:busy() then
						ui.notify("Wait for the current run to finish", "warning")
						return false, "Wait for the current run to finish"
					end
					local session = ctx:inject("session")
					local owner = session and session.info and session:info().id or nil
					ctx:spawn(function()
						if owner and (not session or session:info().id ~= owner) then
							return
						end
						local ok, err, kind = compact.run(compact, ctx, args)
						if not ok and kind ~= "cancelled" then
							ui.notify("Compaction skipped: " .. tostring(err), "warning")
						end
						mare.ui.working(nil)
					end)
				end,
			})
		end
		-- the configured model at startup: a budget that doesn't work is reported right away
		ctx:spawn(function()
			local okm, m = pcall(ctx.llm.current, ctx.llm)
			if okm and m then
				check_model(m)
			end
		end)
	end,
}
