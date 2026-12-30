-- compact: staged context compaction. Measure first, avoid model calls when
-- possible, never replace what wasn't summarized, the original always stays in the session log.
--
-- Threshold: min(0.9 × window, window − output reserve −
-- headroom_tokens); a model whose message or pressure budget is ≤ 0 is a configuration error.
-- The prepared budget includes the request and its one parameter mapping. A later
-- provider/request listener can still change the wire cap, outside that budget.
--
-- Stages (in `stages` order; re-measured after each, stop once below the threshold):
--   prune old tool outputs → head + tail + where the original is; persisted on its own, never
--            undone
--   offload older images → attachment files referenced by path; persisted on its own, never undone
--   remote provider-side compaction (OpenAI /responses/compact)
--   local structured summary, incremental: previous summary + newer messages merged
--            with the UPDATE prompt, so the input is bounded. A request that is still too long
--            drops the oldest protocol units (a tool call with its results);
--            the previous summary is never dropped; what was dropped is recorded and said.
-- A summary stage is one atomic replacement: summarized, checked, persisted, then swapped in —
-- otherwise nothing changes.
--
-- Reject non-converging summaries before persistence and stop after three failed candidates.
--
-- Close to the threshold the local summary is already written in the background, over the prefix
-- the provider has just cached, and held: automatic compaction swaps it in instead of making the
-- turn wait for a request (lua/compact/background.lua).
--
-- Two layers: this file registers the service, hooks, commands and config and
-- keeps the cheap per-request measuring; the stages, summary requests and the run loop
-- (lua/compact/stages.lua, with prune / offload and their persistence in
-- lua/compact/projection.lua) and the per-source breakdown (lua/compact/context.lua) load on
-- first use.

return {
	name = "compact",
	inject = { "agent", "llm", "bus", "task" },
	provide = { "compact" },
	config_schema = {
		auto = { type = "boolean", default = true, desc = "Compact automatically when the threshold is reached." },
		-- trigger: min(threshold_ratio × window, window − output reserve −
		-- headroom_tokens); or an explicit token count, also per model:
		-- model_thresholds = { ["openai/gpt-6.1-terra"] = { ratio = 0.8, headroom_tokens = 32768 } }
		threshold_ratio = {
			type = "number",
			default = 0.9,
			desc = "Share of the context window that triggers compaction.",
		},
		headroom_tokens = {
			type = "integer",
			default = 32768,
			desc = "Tokens kept free of the window besides the output reserve.",
		},
		threshold_tokens = { type = "number", desc = "Explicit trigger as a token count." },
		model_thresholds = { type = "map", default = {}, desc = "Per-model trigger overrides by model ref." },
		keep_recent_tokens = {
			type = "integer",
			default = 20000,
			desc = "Recent context kept verbatim after a summary.",
		},
		recent_user_tokens = {
			type = "integer",
			default = 20000,
			desc = "Older user messages kept verbatim.",
		},
		stages = {
			type = "list",
			items = { type = "string" },
			default = { "prune", "offload", "remote", "local" },
			desc = "Compaction stages, in order.",
		},
		-- The configured protect tail and saving floor are the first prune tier. When the context is
		-- over threshold and that tier cannot progress, the fallback scales them to the target budget.
		prune_protect_tokens = {
			type = "integer",
			default = 40000,
			desc = "Preferred recent-token tail; over-threshold fallback may reduce it to at most half of the target budget if needed to make progress.",
		},
		prune_min_saving_tokens = {
			type = "integer",
			default = 20000,
			desc = "Preferred minimum saving; over-threshold fallback may reduce it to at most one quarter of the target budget. Overflow may bypass this floor when the configured tail permits pruning.",
		},
		-- tool-result pruner defaults (code points): outputs over 8192 keep the first 4096 and
		-- the last 1024
		prune_tool_result_chars = {
			type = "integer",
			default = 8192,
			desc = "Tool results longer than this are pruned.",
		},
		prune_head_chars = {
			type = "integer",
			default = 4096,
			desc = "Characters kept from the head of a pruned result.",
		},
		prune_tail_chars = {
			type = "integer",
			default = 1024,
			desc = "Characters kept from the tail of a pruned result.",
		},
		offload_keep_images = { type = "integer", default = 2, desc = "The most recent images stay inline." },
		remote = {
			type = "boolean",
			default = true,
			desc = "Run the provider-side compaction stage (can also be removed from `stages`).",
		},
		summary_model = {
			type = "string",
			desc = "Model ref for local summaries, e.g. a cheaper one, or `auxiliary` (the `llm` option `auxiliary_model`).",
		},
		summary_prompt = {
			type = "string",
			desc = "Replaces the local summary format and merge rules (also ~/.config/mare/COMPACT.md). Ignored by the remote stage; set remote = false to disable it.",
		},
		summary_max_tokens = { type = "number", desc = "Output cap of a summary request; default headroom." },
		failure_backoff_ms = { type = "integer", default = 30000, desc = "Initial backoff after a failed compaction." },
		failure_backoff_max_ms = {
			type = "integer",
			default = 600000,
			desc = "Largest backoff after repeated failures.",
		},
		-- scale the retained tail with the model's message budget
		retain_ratio = {
			type = "number",
			default = 0.16,
			desc = "Share of the message budget retained after a summary.",
		},
		background = {
			type = "boolean",
			default = true,
			desc = "Summarize ahead of the threshold in the background so automatic compaction can swap it in.",
		},
	},
	apply = function(ctx, cfg)
		-- mutable state shared with the implementation modules (lua/compact/*)
		local S = {
			busy = false,
			---@type mare.Token|nil
			token = nil, -- cancellation for the running stage (Esc / abort)
			version = 0, -- context version: bumped whenever compaction changes the context
			usage_version = -1, -- the version the provider-reported usage belongs to
			context_estimated = false, -- true when usage:context_tokens() holds a local estimate rather than provider usage
			usage_overhead_epoch = nil,
			usage_tools_rev = nil,
			usage_msg_count = nil,
			local_at_usage = nil,
			usage_at = nil, -- when the latest measured reply ended (mare.task.clock): its prompt cache's age
			pending_request = nil,
			---@type { model_ref: string, system: string|nil, tools: table|nil, output_schema: any, reserved: number|nil }|nil
			last_request = nil, -- the last prepare_request's model/system/tools, reused by turn-end background starts
			---@type table|nil
			background = nil, -- the summary being written or held ahead of the threshold (lua/compact/background.lua)
			background_failures = 0, -- background summaries that failed since the last compaction, model switch or session reset
			---@type { focus: string|nil }|nil
			pending_manual = nil, -- /compact requested during a turn, run at the next step boundary or turn end
			overhead_epoch = 0,
			overhead_cache = nil,
			warned_near = false,
			last_compacted = nil, -- suppress another auto run until the context grows
			stalled = false, -- circuit open until the context has room or is reset
			length_cap_key = nil, -- deterministic length-cap key for the failing auto-compaction input/budget
			fail_backoff = nil,
			retry_at = 0,
		}
		function S.invalidate_overhead()
			S.overhead_epoch = S.overhead_epoch + 1
			S.overhead_cache = nil
		end
		function S.discard_background(keep_failures)
			local job = S.background
			S.background = nil
			if not keep_failures then
				S.background_failures = 0
			end
			if job then
				job.token:cancel()
			end
		end
		function S.queue_pending_manual(focus)
			S.pending_manual = { focus = focus }
			ctx.bus:emit("compact/queued", { queued = true, focus = focus })
		end
		function S.clear_pending_manual()
			local pending = S.pending_manual
			if not pending then
				return nil
			end
			S.pending_manual = nil
			ctx.bus:emit("compact/queued", { queued = false })
			return pending
		end
		local MAX_SUMMARY_PROMPT_BYTES = 256 * 1024
		local last_prompt_warn = nil
		local function warn_summary_prompt(msg)
			if last_prompt_warn == msg then
				return
			end
			last_prompt_warn = msg
			mare.log("warn", msg)
			ctx.bus:emit("host/notice", { level = "warning", text = msg })
			if mare.ui.connected() then
				ui.notify(msg, "warning")
			end
		end
		--- User-supplied summary policy text and source (`summary_prompt` option > user `COMPACT.md` > built-in).
		--- Reads `COMPACT.md` from `mare.paths.config` only, never from a project directory.
		--- Returns `text, source, problem`.
		local function read_summary_policy(notify)
			local opt = cfg.summary_prompt
			if type(opt) == "string" and opt:find("%S") then
				last_prompt_warn = nil
				return opt, "the compact plugin's `summary_prompt` option", nil
			end
			local config_dir = mare.paths and mare.paths.config
			if type(config_dir) ~= "string" or config_dir == "" then
				last_prompt_warn = nil
				return nil, nil, nil
			end
			local path = config_dir .. "/COMPACT.md"
			local text, err, kind = mare.fs.read(path, { max_bytes = MAX_SUMMARY_PROMPT_BYTES })
			if not text then
				if kind == "not_found" then
					last_prompt_warn = nil
					return nil, nil, nil
				end
				local msg = kind == "too_large"
						and ("COMPACT.md exceeds %d bytes; using built-in summary prompt"):format(
							MAX_SUMMARY_PROMPT_BYTES
						)
					or ("COMPACT.md could not be read (%s); using built-in summary prompt"):format(tostring(err))
				if notify then
					warn_summary_prompt(msg)
				end
				return nil, nil, msg
			end
			text = require("mare_lib").strip_utf8_bom(text)
			if not text:find("%S") then
				local msg = "COMPACT.md is empty; using built-in summary prompt"
				if notify then
					warn_summary_prompt(msg)
				end
				return nil, nil, msg
			end
			last_prompt_warn = nil
			return text, path, nil
		end
		S.summary_policy = function()
			return read_summary_policy(true)
		end
		function S.reset_compaction_guard()
			S.warned_near = false
			S.last_compacted = nil
			S.stalled = false
			S.length_cap_key = nil
			S.fail_backoff = nil
			S.retry_at = 0
		end
		-- the optional services, read on each call: S.svc.<name> is the
		-- service while it is up, nil otherwise (each held by a follower fiber)
		local mare_lib = require("mare_lib")
		S.svc = mare_lib.followers(ctx, { "session", "usage", "context", "tools", "todo" })
		-- Every path that clears `busy` calls this: work deferred while compacting (the agent's
		-- woken notifications) waits on `compact/idle`, not on a result event some paths skip.
		-- Spawned: callers include `<close>` handlers, which must not yield.
		function S.released()
			ctx:spawn(function()
				if not S.busy then
					ctx.bus:emit("compact/idle", {})
				end
			end)
		end

		-- Synchronous config validation during `apply` via the lightweight shared budget module.
		local budget = require("compact.budget")
		local function is_headroom_explicit()
			local raw = mare.config and mare.config.plugins and mare.config.plugins.compact
			return type(raw) == "table" and raw.headroom_tokens ~= nil
		end
		S.headroom_explicit = is_headroom_explicit
		local valid, config_error = budget.validate_config(cfg)
		if not valid then
			error(config_error, 0)
		end

		-- Cold submodules load on first real use, keeping `compact:apply` free of heavy requires.
		local BUILTIN_STAGES = { prune = true, offload = true, remote = true, ["local"] = true }
		local has_stage_fn
		local last_stage_warnings_key = nil
		local function validate_stages()
			local warnings = {}
			for _, name in ipairs(type(cfg.stages) == "table" and cfg.stages or {}) do
				local known = type(name) == "string"
					and (BUILTIN_STAGES[name] or (has_stage_fn ~= nil and has_stage_fn(name)))
				if not known then
					warnings[#warnings + 1] = ("compact.stages: unknown stage %q (expected prune, offload, remote, local, or a registered stage)"):format(
						tostring(name)
					)
				end
			end
			if mare.config_set_warnings then
				mare.config_set_warnings("compact", #warnings > 0 and warnings or nil)
			end
			local key = table.concat(warnings, "\0")
			if key ~= "" and key ~= last_stage_warnings_key then
				last_stage_warnings_key = key
				for _, msg in ipairs(warnings) do
					mare.log("warn", "config: " .. msg)
				end
			elseif key == "" then
				last_stage_warnings_key = nil
			end
			return warnings
		end
		local metrics_mod
		local function get_metrics()
			if not metrics_mod then
				metrics_mod = require("compact.measure").create(ctx, cfg, S)
			end
			return metrics_mod
		end
		local svc_mod, run_compact_fn, start_background_fn
		local function get_service()
			if not svc_mod then
				svc_mod, run_compact_fn, has_stage_fn, start_background_fn = require("compact.service").create(
					ctx,
					cfg,
					S,
					get_metrics(),
					function()
						if mare.app.ready() then
							validate_stages()
						end
					end
				)
			end
			return svc_mod, run_compact_fn, start_background_fn
		end
		local hooks_mod
		local compact = {}
		local function get_hooks()
			if not hooks_mod then
				local _, run_compact, start_background = get_service()
				hooks_mod =
					require("compact.hooks").create(ctx, cfg, S, get_metrics(), compact, run_compact, start_background)
			end
			return hooks_mod
		end

		local function check_model_budget(model)
			if not model then
				return
			end
			local _, err = budget.compute(cfg, model, nil, is_headroom_explicit())
			if err then
				ctx.bus:emit("host/notice", { level = "error", text = err })
				if mare.ui.connected() then
					ui.notify(err, "error")
				end
			end
		end

		local function tools_revision()
			local tools_svc = S.svc.tools or ctx:get("tools")
			return tools_svc and tools_svc.revision and tools_svc:revision() or 0
		end
		local function estimate_local_at_usage(msgs, count, model_ref, extra_tokens)
			local m_api = get_metrics()
			local prefix = {}
			for i = 1, count do
				prefix[i] = msgs[i]
			end
			local target_model = (model_ref and ctx.llm:resolve(model_ref)) or ctx.llm:current()
			local ok, oh = pcall(m_api.overhead_cached, target_model)
			return m_api.estimate(prefix) + (ok and oh or 0) + (extra_tokens or 0)
		end
		local function pending_local_for(model_ref)
			local pending = S.pending_request
			if
				type(pending) == "table"
				and pending.version == S.version
				and pending.model == model_ref
				and pending.overhead_epoch == S.overhead_epoch
				and pending.tools_rev == tools_revision()
			then
				return pending.tokens
			end
			return nil
		end

		local function record_provider_usage(model_ref, msg_count, local_at_usage)
			S.usage_version = S.version
			S.context_estimated = false
			S.usage_model = model_ref
			S.usage_overhead_epoch = S.overhead_epoch
			S.usage_tools_rev = tools_revision()
			S.usage_msg_count = msg_count
			S.local_at_usage = local_at_usage
		end
		local function clear_provider_usage()
			S.usage_model = nil
			S.usage_overhead_epoch = nil
			S.usage_tools_rev = nil
			S.usage_msg_count = nil
			S.local_at_usage = nil
			S.usage_at = nil
			S.pending_request = nil
		end

		ctx:on("turn/started", function(ev)
			S.active_turn_id = type(ev) == "table" and ev.turn_id or nil
		end)
		ctx:on("turn/completed", function(ev)
			S.active_turn_id = nil
			local reason = type(ev) == "table" and ev.termination_reason or nil
			if reason == "interrupted" then
				if S.pending_manual then
					S.clear_pending_manual()
					if mare.ui.connected() then
						ui.notify("Queued compaction dropped", "info")
					end
				end
				-- Esc stops the spending; a finished summary costs nothing to keep
				if S.background and S.background.status == "running" then
					S.discard_background(true)
				end
			elseif S.pending_manual and not S.busy then
				local pending = S.pending_manual
				local claim = mare.task.token()
				-- Claim synchronously before yielding so wake_pending holds queued follow-ups.
				S.busy = true
				S.token = claim
				S.pending_manual = nil
				ctx.bus:emit("compact/queued", { queued = false })
				local hooks = get_hooks()
				ctx:spawn(function()
					hooks.run_queued(pending.focus, claim)
				end)
			elseif
				reason == "completed"
				and cfg.background
				and cfg.auto
				and mare.mode ~= "print"
				and mare.mode ~= "json"
				and mare.mode ~= "child"
				and S.last_request
				and not S.busy
				and not S.transaction
				and not S.target_model
			then
				get_hooks().on_turn_completed()
			end
		end)
		ctx:on("item/completed", function(ev)
			local m = ev and ev.item and ev.item.message
			if m and m.role == "assistant" and mare_lib.has_usage_counts(m.usage) then
				local cur = ctx.llm:current()
				local model_ref = (type(m.provider_id) == "string" and type(m.model_id) == "string")
						and (m.provider_id .. "/" .. m.model_id)
					or (type(cur) == "table" and cur.ref or nil)
				local msgs = ctx.agent:messages()
				local idx = #msgs
				local entry_id = ev and ev.item and ev.item.entry_id or nil
				local sess = S.svc.session
				for i = #msgs, 1, -1 do
					if
						msgs[i] == m
						or (entry_id ~= nil and sess and sess.entry_id and sess:entry_id(msgs[i]) == entry_id)
					then
						idx = i
						break
					end
				end
				local base_local = pending_local_for(model_ref)
				local local_at = base_local and (base_local + mare_lib.message_tokens(m))
					or estimate_local_at_usage(msgs, idx, model_ref)
				S.pending_request = nil
				record_provider_usage(model_ref, idx, local_at)
				S.usage_at = mare.task.clock()
			end
		end)
		ctx:on("llm/usage", function(ev)
			if
				type(ev) == "table"
				and (ev.purpose == nil or ev.purpose == "chat" or ev.purpose == "agent")
				and mare_lib.has_usage_counts(ev.usage)
			then
				local cur = ctx.llm:current()
				local model_ref = (type(ev.model_ref) == "string" and ev.model_ref ~= "" and ev.model_ref)
					or (type(cur) == "table" and cur.ref or nil)
				local msgs = ctx.agent:messages()
				local out_tokens = tonumber(ev.usage.output) or 0
				local base_local = pending_local_for(model_ref)
				local local_at = base_local and (base_local + out_tokens)
					or estimate_local_at_usage(msgs, #msgs, model_ref, out_tokens)
				record_provider_usage(model_ref, #msgs, local_at)
			end
		end)
		ctx:on("session/new", function()
			S.warned_near = false
			S.version = S.version + 1
			S.usage_version = -1
			S.context_estimated = false
			S.prepared = nil
			S.last_request = nil
			S.discard_background()
			S.clear_pending_manual()
			clear_provider_usage()
			S.reset_compaction_guard()
		end)
		ctx:on("session/loaded", function(ev)
			S.invalidate_overhead()
			S.reset_compaction_guard()
			-- A CLI override or a compaction/projection in the session log after the last
			-- assistant usage invalidates old provider usage so it must not become current again
			-- when session restoration completes.
			S.prepared = nil
			S.last_request = nil
			S.discard_background()
			S.clear_pending_manual()
			clear_provider_usage()
			if mare_lib.session_usage_stale(S.svc.session, ev) then
				S.usage_version = -1
				S.context_estimated = true
				if S.svc.usage then
					local m = get_metrics()
					local ag = ctx.agent
					local msgs = (ev and ev.messages) or ag:messages()
					local ok, oh = pcall(m.overhead)
					S.svc.usage:set_context(m.estimate(msgs) + (ok and oh or 0))
				end
			else
				local msgs = (ev and ev.messages) or ctx.agent:messages()
				local found = false
				for i = #msgs, 1, -1 do
					local m = msgs[i] --[[@as table<string, any>]]
					if m.role == "assistant" and mare_lib.has_usage_counts(m.usage) then
						local cur = ctx.llm:current()
						local model_ref = (type(m.provider_id) == "string" and type(m.model_id) == "string")
								and (m.provider_id .. "/" .. m.model_id)
							or (type(cur) == "table" and cur.ref or nil)
						record_provider_usage(model_ref, i, estimate_local_at_usage(msgs, i, model_ref))
						found = true
						break
					end
				end
				if not found then
					S.usage_version = -1
					S.context_estimated = #msgs > 0
				end
			end
		end)
		ctx:on("llm/model-changed", function(ev)
			if not (type(ev) == "table" and ev.params_only) then
				S.invalidate_overhead()
				S.reset_compaction_guard()
				S.prepared = nil
				S.last_request = nil
				S.discard_background()
				local next_ref = type(ev) == "table" and type(ev.model) == "table" and ev.model.ref or nil
				if S.usage_model and next_ref and S.usage_model ~= next_ref then
					S.usage_version = -1
					S.context_estimated = true
					clear_provider_usage()
				end
				check_model_budget(ev and ev.model)
			end
		end)
		for _, ev_name in ipairs({
			"workspace/changed",
			"approval/changed",
			"permission/changed",
			"sandbox/changed",
			"mcp/changed",
			"reload/completed",
		}) do
			ctx:on(ev_name, function()
				S.invalidate_overhead()
			end)
		end
		ctx:on("llm/login", function()
			S.stalled = false
			S.fail_backoff = nil
			S.retry_at = 0
		end)
		ctx:on("llm/providers-changed", function()
			S.stalled = false
			S.fail_backoff = nil
			S.retry_at = 0
		end)
		ctx:on("llm/model-changing", function(ev)
			return get_hooks().on_model_changing(ev)
		end, { timeout_ms = false })
		ctx:on("compact/overflow", function(req)
			return get_hooks().on_overflow(req)
		end)
		ctx:on("compact/started", function()
			if mare.ui.connected() then
				mare.ui.working("Compacting conversation")
			end
		end)
		ctx:on("compact/completed", function(ev)
			if ev.status == "completed" then
				S.discard_background()
			end
			return get_hooks().on_completed(ev)
		end)
		ctx:on("compact/idle", function()
			if mare.ui.connected() then
				mare.ui.working(nil)
			end
		end)
		-- Esc / Ctrl+C stop a running compaction without taking over normal interrupts when idle.
		ctx:inject({ "ui" }, function(sub)
			sub.ui:handler("interrupt", "compact", { order = 20 }, function()
				if S.token and not S.token:is_cancelled() then
					S.token:cancel()
					return true
				end
				return false
			end)
			sub.ui:widget("compact-queued", {
				slot = "above-editor",
				order = -11,
				render = function(width)
					local pending = S.pending_manual
					if not pending then
						return nil
					end
					local ascii = ui.icon_set and ui.icon_set() == "ascii"
					local mark = ascii and "  > " or "  ↳ "
					local note = "  (queued · /compact --cancel)"
					local label = pending.focus and ("/compact " .. pending.focus:gsub("%s+", " ")) or "/compact"
					local body = mare.text.trunc_width(
						label,
						math.max(10, width - mare.text.width(mark) - mare.text.width(note))
					)
					return ui.Line({
						ui.Span(mark):hl("MareDim"),
						ui.Span(body):hl("MareMuted"),
						ui.Span(note):hl("MareDim"),
					})
				end,
			})
			sub:on("compact/queued", function()
				sub.ui:invalidate("compact-queued")
			end)
		end)
		ctx:inject({ "commands" }, function(sub)
			sub.commands:register("compact", {
				args = "[focus|--cancel]",
				auto_execute = true,
				description = "Compact the conversation (/compact [focus|--cancel])",
				run = function(args)
					return get_hooks().run_command(args)
				end,
			})
		end)
		-- Report an invalid configured model budget once the app is ready (and immediately on
		-- `/reload` after startup has already completed) without loading cold modules.
		local budget_checked = false
		local function schedule_model_budget_check()
			if budget_checked then
				return
			end
			budget_checked = true
			ctx:spawn(function()
				local okm, m = pcall(ctx.llm.current, ctx.llm)
				if okm and m then
					check_model_budget(m)
				end
			end)
		end
		ctx:effect(function()
			return function()
				if mare.config_set_warnings then
					mare.config_set_warnings("compact", nil)
				end
			end
		end, "compact config warnings")
		ctx:on("kernel/doctor", function(checks)
			local warnings = validate_stages()
			if #warnings > 0 and type(checks) == "table" then
				checks[#checks + 1] = {
					name = "compact stages",
					ok = false,
					detail = table.concat(warnings, "; "),
				}
			end
			if type(checks) == "table" then
				local _, source, problem = read_summary_policy(false)
				if source then
					checks[#checks + 1] = {
						name = "compaction summary prompt",
						ok = true,
						warn = true,
						detail = "replaced by " .. source,
					}
				elseif problem then
					checks[#checks + 1] = {
						name = "compaction summary prompt",
						ok = true,
						warn = true,
						detail = problem,
					}
				end
			end
		end)

		compact.register_stage = function(self, caller, name, fn, opts)
			return get_service().register_stage(self, caller, name, fn, opts)
		end
		compact.measure = function(self, caller, opts)
			return get_service().measure(self, caller, opts)
		end
		compact.threshold = function(_, _, model)
			if not cfg.auto then
				return nil
			end
			return (get_metrics().threshold(model))
		end
		compact.offload_images = function(self, caller, opts)
			return get_service().offload_images(self, caller, opts)
		end
		compact.cancel = function(_, _)
			if S.token then
				S.token:cancel()
			end
			if S.pending_manual then
				S.clear_pending_manual()
			end
		end
		compact.busy = function(_, _)
			return S.busy
		end
		compact.run = function(self, caller, instructions, opts)
			return get_service().run(self, caller, instructions, opts)
		end
		compact.prepare_request = function(_, _, req, history)
			return get_hooks().prepare_request(req, history)
		end
		mare_lib.service(ctx, "compact", compact)
		local function on_ready_or_reloaded()
			validate_stages()
			schedule_model_budget_check()
		end
		ctx:on_ready(on_ready_or_reloaded)
		ctx:on("reload/completed", on_ready_or_reloaded)
	end,
}
