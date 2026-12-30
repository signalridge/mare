-- compact.background: the local summary written ahead of the threshold. Once the context is
-- close to the limit, everything before the latest measured reply (the prefix the provider has
-- just cached) is summarized in the background; the summary is held, not applied. When automatic
-- compaction is due, `adopt` runs the normal local stage with the same cut and the stage reuses
-- the held summary, so there is one commit path. Part of the `compact` plugin
-- (plugins/compact.lua), loaded by lua/compact/service.lua and the local stage.
local M = {}

-- Writing a summary takes 30-60 s; how far ahead to start depends on what a turn adds in that
-- time, not on the window, so the lead is a fixed count (halved room on small windows).
local LEAD_TOKENS = 60000
-- Providers keep a prompt cache for 5 minutes; start only with 30 s of it left.
local CACHE_WARM_MS = 270000
-- Failed jobs after which none starts until the next compaction.
local MAX_FAILURES = 2
-- Replace a ready summary once the verbatim tail after its cut exceeds this share of the message budget.
local TAIL_SHARE = 0.4

local function prefix_hash(raw, count)
	local ok, hash = pcall(function()
		return mare.crypto.sha256(mare.json.encode(table.move(raw, 1, count, 1, {})))
	end)
	return ok and hash or nil
end

--- the messages before the cut are still the ones the job summarized; what follows may grow
local function same_prefix(job, raw)
	if raw[#job.prefix_ids + 1] ~= job.cut_entry then
		return false
	end
	for i, m in ipairs(job.prefix_ids) do
		if raw[i] ~= m then
			return false
		end
	end
	return true
end

--- Whether a finished job's summary is what the local stage would request for this candidate.
--- Messages appended after the cut do not matter; anything before it does.
function M.reusable(job, plan, cand, input_hash)
	if not (job and same_prefix(job, plan.raw)) then
		return false
	end
	local r = job.result
	return plan.msgs[plan.cut] == job.cut_entry
		and cand.instruction == job.instruction
		and input_hash == r.input_hash
		and plan.start == r.start
		and cand.history_end == r.history_end
		and prefix_hash(plan.raw, #job.prefix_ids) == job.prefix_hash
end

--- D: { ctx, cfg, S, metrics, stages, SUMMARY_STAGES, builtin_stages, impl = fun() → the loaded
--- lua/compact/stages.lua }
function M.create(D)
	local ctx, cfg, S, metrics = D.ctx, D.cfg, D.S, D.metrics

	--- Whether the next compaction would get as far as the built-in local stage: no model call is
	--- made ahead of time when pruning can do the job or another summary stage comes first.
	local function reaches_local_stage(model)
		for _, name in ipairs(cfg.stages) do
			local builtin = D.stages[name] ~= nil and D.stages[name] == D.builtin_stages[name]
			if name == "local" then
				return builtin
			elseif builtin and name == "prune" then
				if D.impl().prune({ dry_run = true, over = true }) then
					return false
				end
			elseif builtin and name == "remote" then
				local llm = ctx.llm
				if
					cfg.remote
					and llm.compact_remote
					and not (llm.supports_remote_compact and not llm:supports_remote_compact(model))
				then
					return false
				end
			elseif D.SUMMARY_STAGES[name] then
				return false
			end
		end
		return false
	end

	--- the job still describes this conversation and would be asked of the same model
	local function current(job, raw)
		return job.version == S.version
			and job.model_ref == D.impl().summarize.summary_model().ref
			and same_prefix(job, raw)
	end

	--- A ready summary whose verbatim tail grew past 40% of the message budget fell behind.
	local function fell_behind(job, raw, req)
		if job.status ~= "ready" then
			return false
		end
		local reserved = req.params_overlay and req.params_overlay.reserved or req.max_tokens
		local b = metrics.budgets(req.model, reserved)
		if not b then
			return false
		end
		local tail = table.move(raw, #job.prefix_ids + 1, #raw, 1, {})
		return metrics.estimate(tail) > math.floor(b.message * TAIL_SHARE)
	end

	--- Start summarizing in the background when the prepared request is close to the limit.
	--- `prepared()` builds the `S.prepared` of this request, so planning measures exactly it.
	local function maybe_start(req, used, limit, prepared, opts)
		if
			not cfg.background
			or mare.mode == "child"
			or S.transaction
			or S.target_model
			or S.background_failures >= MAX_FAILURES
		then
			return
		end
		local allow_over = type(opts) == "table" and opts.allow_over == true
		-- On prepare_request, over the limit without a compaction means automatic compaction is
		-- held back; at turn end the reply may just have crossed the threshold for the next turn.
		local lead = math.min(LEAD_TOKENS, (limit - (S.last_compacted or 0)) / 2)
		if (not allow_over and used > limit) or used < limit - lead or not metrics.usage_valid(req.model) then
			return
		end
		local raw = ctx.agent:messages()
		local anchor = S.usage_msg_count and raw[S.usage_msg_count]
		if not anchor or anchor.role ~= "assistant" then
			return
		end
		if S.background then
			if current(S.background, raw) then
				if not fell_behind(S.background, raw, req) or S.background.cut_entry == anchor then
					return
				end
			end
			S.discard_background(true)
		end
		local impl = D.impl()
		local model = impl.summarize.summary_model()
		if model.ref == req.model.ref and not (S.usage_at and mare.task.clock() - S.usage_at < CACHE_WARM_MS) then
			return
		end
		S.prepared = prepared()
		local planned <close> = setmetatable({}, {
			__close = function()
				S.prepared = nil
			end,
		})
		if not reaches_local_stage(req.model) then
			return
		end
		local st, cand, action = { reason = "auto", over = true, fixed_cut = anchor }, nil, nil
		repeat
			cand, _, action = impl.plan.prepare_candidate(st)
		until action ~= "retry"
		if not cand or #cand.summary_units == 0 then
			return
		end
		local plan = cand.plan
		for i = plan.start, plan.cut - 1 do
			-- offloading an image persists, which only a compaction may do
			if plan.msgs[i].role ~= "assistant" and impl.plan.image_count(plan.msgs[i]) > 0 then
				return
			end
		end
		local cut_index = S.usage_msg_count
		local input_hash, hash = impl.plan.input_hash(cand), prefix_hash(raw, cut_index - 1)
		if not (input_hash and hash) then
			return
		end
		local token, leg = mare.task.token(), cand.legs[1]
		local job = {
			status = "running",
			token = token,
			version = S.version,
			model_ref = model.ref,
			cut_entry = anchor,
			prefix_ids = table.move(raw, 1, cut_index - 1, 1, {}),
			prefix_hash = hash,
			instruction = cand.instruction,
			result = {
				input_hash = input_hash,
				start = plan.start,
				history_end = cand.history_end,
				prev_text = cand.prev_text,
				has_main_leg = true,
			},
		}
		local detached = { cancel = token, system = req.system, tools = req.tools, model_ref = req.model.ref }
		S.background = job
		job.task = ctx:spawn(function()
			local ok, summary, dropped =
				pcall(impl.summarize.summarize, leg.prefix, leg.units, leg.instruction, { detached = detached })
			if token:is_cancelled() then
				return
			end
			if ok and summary then
				job.result.summary, job.result.dropped = summary, dropped
				job.status = "ready"
				return
			end
			job.status = "failed"
			S.background_failures = S.background_failures + 1
			if S.background == job then
				S.background = nil
			end
			mare.log("warn", "background summary failed: " .. tostring(ok and dropped or summary))
		end)
	end

	--- The `precomputed` pseudo-stage, before the configured stages: wait for the job if it is
	--- still running, then compact at its cut. Not adopted → the configured stages run as usual.
	local function adopt(st, token)
		local job = S.background
		local usable = job and current(job, ctx.agent:messages())
		if usable and job.status == "running" then
			mare.task.select(function()
				job.task:wait()
			end, function()
				token:wait()
			end)
		end
		S.background = nil
		if not usable or token:is_cancelled() or job.status ~= "ready" then
			job.token:cancel()
			return false, "background summary not used"
		end
		-- its own state: a held summary that doesn't fit must not use up the stages' attempts
		local own = { reason = st.reason, over = st.over, fixed_cut = job.cut_entry, precomputed = job }
		local ok, err = D.impl().local_(own)
		st.stop = own.stop
		if not ok then
			return false, own.stop and err or "background summary not used"
		end
		st.summary, st.precomputed = own.summary, own.reused or nil
		return true
	end

	return { maybe_start = maybe_start, adopt = adopt }
end

return M
