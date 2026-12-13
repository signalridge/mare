-- compact.stages.local_summary: preserved user messages and the local (structured summary)
-- stage, stored into the shared stage table; part of the lazy `compact.stages` module (lua/compact/stages.lua),
-- loaded at the start of its factory, i.e. on the first compaction.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local S = D.S
	local wrap_summary_text = require("mare_lib").compaction_summary_wrap
	local msg_tokens, estimate = D.msg_tokens, D.estimate
	local P = D.prompts
	local SYSTEM, SUMMARIZE, UPDATE, TURN_PREFIX = P.SYSTEM, P.SUMMARIZE, P.UPDATE, P.TURN_PREFIX
	local Z = D.summarize
	local text_of, cp_head, id_of, units_of, summarize, repair_tool_order =
		Z.text_of, Z.cp_head, Z.id_of, Z.units_of, Z.summarize, Z.repair_tool_order
	local cut_point, turn_start, track_files = D.cut.cut_point, D.cut.turn_start, D.cut.track_files
	local persist_projection, offload_plan, stage_impl = D.persist_projection, D.offload_plan, D.stage_impl
	local commit, strip_summary, recovery_footer = D.commit.commit, D.commit.strip_summary, D.commit.recovery_footer
	local TRUNCATED = "\n[... truncated to fit the compacted context ...]"

	--- a verbatim-retention budget (keep_recent_tokens, recent_user_tokens) capped at
	--- retain_ratio × the message budget.
	local function retain(n)
		local budget = D.budgets()
		return budget and math.min(n, math.floor(budget.message * cfg.retain_ratio)) or n
	end

	local function is_reference_block(b)
		if type(b) ~= "table" then
			return false
		end
		if b.type == "mention" or b.type == "image" then
			return true
		end
		if b.type == "text" and type(b.text) == "string" then
			return b.text:match("^%s*%[Attachment:%s+[^\r\n]+%]%s*$") ~= nil
		end
		return false
	end

	local function is_prose_block(b)
		return type(b) == "table"
			and type(b.text) == "string"
			and (b.type == "text" or (type(b.type) == "string" and b.type:find(".", 1, true) ~= nil))
	end

	local function split_user_blocks(m)
		local prose, refs = {}, {}
		for idx, b in ipairs(m.content or {}) do
			if is_reference_block(b) then
				refs[#refs + 1] = { idx = idx, block = b }
			elseif is_prose_block(b) and b.text ~= "" then
				prose[#prose + 1] = { idx = idx, text = b.text }
			end
		end
		return prose, refs
	end

	local function assemble_user_content(m, prose_by_idx, kept_ref_idx)
		local out = {}
		for idx, b in ipairs(m.content or {}) do
			if kept_ref_idx[idx] then
				out[#out + 1] = b
			elseif prose_by_idx[idx] ~= nil then
				out[#out + 1] = prose_by_idx[idx]
			end
		end
		return out
	end

	--- Truncate a preserved user message to `remaining` tokens, budgeting attachment and mention
	--- reference blocks separately and truncating prose in-place without reordering blocks.
	local function truncate_user_message(m, remaining)
		local prose_entries, refs = split_user_blocks(m)
		local kept_ref_idx, ref_blocks = {}, {}
		for _, entry in ipairs(refs) do
			ref_blocks[#ref_blocks + 1] = entry.block
			if msg_tokens({ content = ref_blocks }) <= remaining then
				kept_ref_idx[entry.idx] = true
			else
				ref_blocks[#ref_blocks] = nil
			end
		end
		local content
		if #prose_entries > 0 then
			local all_prose = {}
			for _, entry in ipairs(prose_entries) do
				all_prose[entry.idx] = { type = "text", text = entry.text }
			end
			local full = assemble_user_content(m, all_prose, kept_ref_idx)
			if msg_tokens({ content = full }) <= remaining then
				content = full
			else
				local kept_prose = {}
				local notice = TRUNCATED:gsub("^%s+", "")
				for i, entry in ipairs(prose_entries) do
					local kept_whole = false
					if i < #prose_entries then
						local next_entry = prose_entries[i + 1]
						kept_prose[entry.idx] = { type = "text", text = entry.text }
						kept_prose[next_entry.idx] = { type = "text", text = notice }
						local fits_with_next = msg_tokens({
							content = assemble_user_content(m, kept_prose, kept_ref_idx),
						}) <= remaining
						kept_prose[next_entry.idx] = nil
						if fits_with_next then
							kept_whole = true
						else
							kept_prose[entry.idx] = nil
						end
					end
					if not kept_whole then
						local base_tokens = msg_tokens({ content = assemble_user_content(m, kept_prose, kept_ref_idx) })
						local prose_budget = remaining - base_tokens
						local n = prose_budget > 0 and math.min(#entry.text, math.max(1, prose_budget * 3)) or 0
						local cut_text = n > 0 and cp_head(entry.text, n) or ""
						while n > 0 do
							kept_prose[entry.idx] = { type = "text", text = cut_text .. TRUNCATED }
							if
								msg_tokens({ content = assemble_user_content(m, kept_prose, kept_ref_idx) })
								<= remaining
							then
								break
							end
							n = n * 3 // 4
							cut_text = cp_head(entry.text, n)
						end
						if n > 0 then
							content = assemble_user_content(m, kept_prose, kept_ref_idx)
						else
							kept_prose[entry.idx] = { type = "text", text = notice }
							local with_notice = assemble_user_content(m, kept_prose, kept_ref_idx)
							if msg_tokens({ content = with_notice }) <= remaining then
								content = with_notice
							else
								kept_prose[entry.idx] = nil
								local fallback = assemble_user_content(m, kept_prose, kept_ref_idx)
								if #fallback > 0 then
									content = fallback
								end
							end
						end
						break
					end
				end
			end
		elseif #ref_blocks > 0 then
			content = assemble_user_content(m, {}, kept_ref_idx)
		end
		if not content or #content == 0 then
			return nil
		end
		local c = table.copy(m)
		c.content = content
		return c
	end

	--- user messages kept verbatim, newest first: while within `budget` (`recent_user_tokens`, see
	--- retain); the one that doesn't fit is truncated to what is left, older ones live on in the
	--- summary only. Candidates are the user messages of the summarized range and those an
	--- earlier compaction kept, so a second compaction doesn't lose them.
	local function preserve_users(msgs, start, cut, budget, max_count)
		local cands = {}
		for i = cut - 1, start, -1 do
			local m = msgs[i]
			if m.role == "user" and not m.compaction and not m.preserved and not m.context_disclosure then
				cands[#cands + 1] = m
			end
		end
		for i = start - 1, 1, -1 do
			if msgs[i].preserved and msgs[i].role == "user" then
				cands[#cands + 1] = msgs[i]
			end
		end
		local preserved, remaining = {}, budget
		for _, m in ipairs(cands) do
			if remaining <= 0 then
				break
			end
			do
				local t = msg_tokens(m)
				if t <= remaining then
					table.insert(preserved, 1, m)
					remaining = remaining - t
				else
					local truncated = truncate_user_message(m, remaining)
					if not truncated then
						break
					end
					table.insert(preserved, 1, truncated)
					break
				end
			end
			if max_count and #preserved >= max_count then
				break
			end
		end
		return preserved
	end

	local function minimal_users(msgs, start, cut)
		local latest = preserve_users(msgs, start, cut, math.huge, 1)[1]
		if not latest then
			return {}
		end
		local prose_entries, refs = split_user_blocks(latest)
		local smallest = msg_tokens(latest)
		if #prose_entries > 0 then
			local stub_tokens = msg_tokens({
				content = { { type = "text", text = cp_head(prose_entries[1].text, 1) .. TRUNCATED } },
			})
			smallest = math.min(smallest, stub_tokens)
		end
		for _, entry in ipairs(refs) do
			smallest = math.min(smallest, msg_tokens({ content = { entry.block } }))
		end
		if #prose_entries == 0 and #refs == 0 then
			smallest = math.min(smallest, msg_tokens({ content = { { type = "text", text = TRUNCATED } } }))
		end
		return preserve_users(msgs, start, cut, smallest, 1)
	end

	--- Select one tier using a lower bound before any summary request.
	local function plan_candidate(st)
		local raw = D.messages()
		if #raw == 0 then
			return nil, "nothing to compact"
		end
		local msgs = repair_tool_order(raw)
		if #msgs == 0 then
			return nil, "nothing to compact"
		end
		-- Even an empty summary has this envelope. If it and the fixed request overhead
		-- already exceed the target, no retained-history choice can possibly converge.
		local empty_envelope = wrap_summary_text("")
		local minimum = D.overhead() + msg_tokens({ content = { { type = "text", text = empty_envelope } } })
		-- mid-turn: the agent is
		-- inside a turn, between its tool results and the next request. The model is trained to
		-- see the summary as the last item then, so nothing is kept after it: the whole turn goes
		-- into the summary and its prompt stays verbatim among the preserved user messages,
		-- before the summary. Mare's initial context (system prompt, AGENTS.md, skills, tools) is
		-- not part of the history but sent with every request, so it is in place already.
		local mid_turn = st.reason ~= "manual"
			and msgs[#msgs].role == "tool_result"
			and ctx.agent.activity ~= nil
			and ctx.agent:activity().busy == true
		local attempt = st.local_attempt or 1
		local scale = attempt == 1 and 1 or (attempt == 2 and 0.5 or 0)
		local cut = (mid_turn or scale == 0) and #msgs + 1
			or cut_point(msgs, math.floor(retain(cfg.keep_recent_tokens) * scale))
		local prev, start = nil, 1
		while start <= #msgs and (msgs[start].compaction or msgs[start].preserved) do
			if msgs[start].compaction then
				prev = msgs[start]
			end
			start = start + 1
		end
		local force_portable_remote = D.S.target_model ~= nil
			and type(prev) == "table"
			and type(prev.remote) == "table"
			and (prev.remote.provider_id ~= D.S.target_model.provider or prev.remote.model_id ~= D.S.target_model.id)
		if not cut and prev then
			cut = #msgs + 1
		end
		if not cut or cut <= 1 then
			-- Manual /compact stays a no-op below target; over-target history may retry the
			-- existing smaller retention tiers.
			if st.reason == "manual" and attempt == 1 and not st.over then
				return nil, "nothing to compact"
			end
			if attempt < 3 then
				st.local_attempt = attempt + 1
				return nil, nil, "retry"
			end
			return nil, "nothing to compact"
		end
		-- A repeated manual compact with no new history is a no-op unless the old summary
		-- itself still leaves the request above the target (or a switch needs portable text).
		if
			not force_portable_remote
			and prev
			and start > #msgs
			and estimate(msgs) + D.overhead() <= D.threshold() * 0.9
		then
			return nil, "nothing to compact"
		end
		if
			not force_portable_remote
			and cut <= start
			and (not prev or estimate(msgs) + D.overhead() <= D.threshold() * 0.9)
		then
			if st.reason == "manual" and attempt == 1 and not st.over then
				return nil, "nothing to compact"
			end
			if not prev and attempt < 3 then
				st.local_attempt = attempt + 1
				return nil, nil, "retry"
			end
			return nil, "nothing to compact"
		end
		if minimum > D.threshold() * 0.9 then
			st.exhausted = true
			return nil, "fixed request overhead leaves no room for a summary below the target"
		end
		-- Select only tiers whose fixed cost fits even with an empty summary. The final
		-- tier uses a minimal latest-user message: an optimistic feasibility bound.
		local preview_kept = {}
		for i = cut, #msgs do
			preview_kept[#preview_kept + 1] = msgs[i]
		end
		local preview_users
		if attempt == 3 then
			preview_users = minimal_users(msgs, start, cut)
		else
			preview_users = preserve_users(msgs, start, cut, math.floor(retain(cfg.recent_user_tokens) * scale))
		end
		-- Offloading a summarized image can make a preserved user message smaller.
		-- Until that projection is known, zero is the safe lower bound for its users.
		local may_offload_image = false
		for i = start, cut - 1 do
			if msgs[i].role == "user" then
				for _, block in ipairs(msgs[i].content or {}) do
					if block.type == "image" then
						may_offload_image = true
					end
				end
			end
		end
		local minimum_candidate = estimate(preview_kept)
			+ (may_offload_image and 0 or estimate(preview_users))
			+ msg_tokens({ content = { { type = "text", text = empty_envelope } } })
		if
			minimum_candidate + D.overhead() > D.threshold() * 0.9
			or (not force_portable_remote and minimum_candidate >= estimate(msgs))
		then
			if attempt < 3 then
				st.local_attempt = attempt + 1
				return nil, nil, "retry"
			end
			st.exhausted = true
			return nil, "no retention tier can fit below the target"
		end
		return {
			raw = raw,
			msgs = msgs,
			mid_turn = mid_turn,
			attempt = attempt,
			scale = scale,
			cut = cut,
			prev = prev,
			start = start,
			force_portable_remote = force_portable_remote,
		}
	end

	local function image_count(m)
		local n = 0
		for _, b in ipairs(m and m.content or {}) do
			if b.type == "image" then
				n = n + 1
			end
		end
		return n
	end

	--- When an earlier prune stage fell back to rewriting inside the prompt-cached prefix,
	--- reuse only the pre-prune messages within `cached_tokens` (leaving messages beyond the
	--- cached prefix in their pruned form) if the summary runs on the same model (same cache
	--- domain), no offloaded image would be reintroduced, and the hybrid request fits the
	--- summary model's input budget.
	local function reusable_cached_summary_input(st, msgs, start, history_end, instruction)
		local snap = st.cached_prefix_snapshot
		local cached_tokens = snap and tonumber(snap.cached_tokens) or 0
		if not snap or cached_tokens <= 0 or D.S.target_model ~= nil or not snap.model_ref then
			return nil
		end
		local model = Z.summary_model and Z.summary_model() or nil
		if not model or model.ref ~= snap.model_ref then
			return nil
		end
		local pre_msgs = repair_tool_order(snap.messages)
		if #pre_msgs ~= #msgs then
			return nil
		end
		for i = 1, #msgs do
			if pre_msgs[i].role ~= msgs[i].role then
				return nil
			end
		end
		local hybrid = {}
		local offset, restored_cached = 0, false
		for i = 1, history_end do
			offset = offset + msg_tokens(pre_msgs[i])
			if offset <= cached_tokens then
				if image_count(pre_msgs[i]) > image_count(msgs[i]) then
					return nil
				end
				hybrid[i] = pre_msgs[i]
				if pre_msgs[i] ~= msgs[i] then
					restored_cached = true
				end
			else
				hybrid[i] = msgs[i]
			end
		end
		if not restored_cached then
			return nil
		end
		local pre_prefix = {}
		for i = 1, start - 1 do
			if not hybrid[i].compaction or hybrid[i].remote then
				pre_prefix[#pre_prefix + 1] = hybrid[i]
			end
		end
		local pre_history = {}
		for i = start, history_end do
			pre_history[#pre_history + 1] = hybrid[i]
		end
		local pre_units = units_of(pre_history)
		if #pre_units == 0 or not (Z.fits_budget and Z.fits_budget(model, pre_prefix, pre_units, instruction)) then
			return nil
		end
		return pre_prefix, pre_units, pre_history
	end

	--- Pure, side-effect-free candidate selection and ordered summary-input construction.
	local function prepare_candidate(st)
		local plan, err, action = plan_candidate(st)
		if not plan then
			return nil, err, action
		end
		local msgs, mid_turn, cut, prev, start = plan.msgs, plan.mid_turn, plan.cut, plan.prev, plan.start
		local split = cut <= #msgs and not mid_turn and msgs[cut].role ~= "user"
		local history_end, turn = cut - 1, nil
		if split then
			local ts = turn_start(msgs, cut)
			if ts and ts >= start then
				history_end = ts - 1
				turn = {}
				for i = ts, cut - 1 do
					turn[#turn + 1] = msgs[i]
				end
			end
		end
		local history = {}
		for i = start, history_end do
			history[#history + 1] = msgs[i]
		end
		if #history == 0 and not turn and not prev then
			return nil, "nothing to compact"
		end
		local focus = (st.instructions and st.instructions ~= "") and ("\n\nAdditional focus: " .. st.instructions)
			or ""
		-- the protected prefix: preserved user messages — replayed as is (prompt cache) and never
		-- dropped. The earlier summary goes in once, as <previous-summary> in the instruction,
		-- not also as the compaction message; a provider-side (remote) one is only readable as
		-- that message, so it stays in the prefix and the request is a fresh summary
		local prefix = {}
		for i = 1, start - 1 do
			if not msgs[i].compaction or msgs[i].remote then
				prefix[#prefix + 1] = msgs[i]
			end
		end
		local prev_text = nil
		if prev and not prev.remote then
			local raw_prev = type(prev.details) == "table"
					and type(prev.details.raw_summary) == "string"
					and prev.details.raw_summary ~= ""
					and prev.details.raw_summary
				or nil
			prev_text = raw_prev or strip_summary(prev.summary or text_of(prev))
		end
		local instruction = SYSTEM
			.. "\n\n"
			.. (prev_text and ("<previous-summary>\n" .. prev_text .. "\n</previous-summary>\n\n" .. UPDATE) or SUMMARIZE)
			.. focus
		local units = units_of(history)
		local summary_prefix, summary_units, summary_history = prefix, units, history
		if #units > 0 then
			local cached_prefix, cached_units, cached_history =
				reusable_cached_summary_input(st, msgs, start, history_end, instruction)
			if cached_prefix then
				summary_prefix, summary_units, summary_history = cached_prefix, cached_units, cached_history
			end
		end
		local legs = {}
		if #summary_units > 0 or (prev and (prev.remote or not turn)) then
			legs[#legs + 1] = {
				name = "main",
				prefix = summary_prefix,
				units = summary_units,
				instruction = instruction,
				opts = plan.force_portable_remote and { allow_expansion = true } or nil,
			}
		end
		if turn then
			legs[#legs + 1] = {
				name = "turn",
				prefix = {},
				units = units_of(turn),
				instruction = SYSTEM .. "\n\n" .. TURN_PREFIX .. focus,
				opts = { allow_expansion = true },
			}
		end
		return {
			plan = plan,
			split = split,
			history_end = history_end,
			turn = turn,
			history = history,
			prev_text = prev_text,
			instruction = instruction,
			summary_prefix = summary_prefix,
			summary_units = summary_units,
			summary_history = summary_history,
			legs = legs,
		}
	end

	local function candidate_legs_match(cand, prev_text_check, recorded_legs)
		if prev_text_check ~= nil and cand.prev_text ~= prev_text_check then
			return false
		end
		if #cand.legs < #recorded_legs then
			return false
		end
		for i, rec in ipairs(recorded_legs) do
			local leg = cand.legs[i]
			if leg.name ~= rec.name then
				return false
			end
			local fp = Z.fingerprint_probe_leg(leg.prefix, leg.units, leg.instruction, leg.opts, rec.attempt)
			if not fp or fp ~= rec.attempt.fingerprint then
				return false
			end
		end
		return true
	end

	local function matches_length_cap(record)
		if type(record) ~= "table" or type(record.legs) ~= "table" or #record.legs == 0 then
			return false
		end
		local attempt_cap = tonumber(record.attempt) or 1
		local prior_tiers = record.prior_tiers or {}
		local first_cand = nil
		for idx = 1, attempt_cap do
			local cand, _, action = prepare_candidate({ reason = "auto", over = true, local_attempt = idx })
			if idx == 1 and cand then
				first_cand = cand
			end
			if idx < attempt_cap then
				local pt = prior_tiers[idx]
				if pt then
					if not cand or not candidate_legs_match(cand, pt.prev_text, pt.legs) then
						return false, first_cand
					end
					if pt.non_kept_tokens then
						local msgs = cand.plan.msgs
						local kept = {}
						for i = cand.plan.cut, #msgs do
							kept[#kept + 1] = msgs[i]
						end
						local live_candidate = pt.non_kept_tokens + estimate(kept)
						local tokens_before = estimate(msgs)
						if
							(cand.plan.force_portable_remote or live_candidate < tokens_before)
							and live_candidate + D.overhead() <= D.threshold() * 0.9
						then
							return false, first_cand
						end
					end
				elseif action ~= "retry" then
					return false, first_cand
				end
			else
				if not cand or cand.plan.attempt ~= attempt_cap then
					return false, first_cand
				end
				if not candidate_legs_match(cand, record.prev_text, record.legs) then
					return false, first_cand
				end
				return true
			end
		end
		return false, first_cand
	end

	--- Evaluate one retention tier. The outer loop selects or retries tiers without
	--- recursively re-entering the stage.
	local function local_candidate(st, prebuilt_cand)
		local function failed(err, kind)
			if kind == "cancelled" or kind == "policy" then
				st.stop = err
				return false, err
			end
			if kind == "length" then
				st.length_capped = true
			end
			-- A provider/request failure is not evidence that the context cannot converge.
			-- The auto-compaction caller applies its normal backoff before trying again.
			return false, err
		end
		local cand = prebuilt_cand
		if not cand then
			local err, action
			cand, err, action = prepare_candidate(st)
			if not cand then
				return false, err, action
			end
		end
		local plan = cand.plan
		local msgs, mid_turn, attempt, scale, cut, prev, start =
			plan.msgs, plan.mid_turn, plan.attempt, plan.scale, plan.cut, plan.prev, plan.start
		local split, history_end, turn, history = cand.split, cand.history_end, cand.turn, cand.history
		-- images inside the summarized range are written out first (never silently dropped)
		local omap, on, offload_failed = offload_plan(msgs, 0, start, cut - 1)
		if offload_failed > 0 then
			st.stop = ("failed to offload %d image(s) before summarizing"):format(offload_failed)
			return false, st.stop
		end
		if on > 0 then
			local new, err = persist_projection(omap, on, "offload", plan.raw)
			if not new then
				st.stop = err or "failed to persist image offload"
				return false, st.stop
			end
			st.local_cache = nil
			return nil, nil, "restart" -- recompute on the offloaded context
		end

		local snapshot = table.copy(plan.raw)
		local snapshot_hash_ok, snapshot_hash = pcall(function()
			return mare.crypto.sha256(mare.json.encode(plan.raw))
		end)
		st.local_candidates = (st.local_candidates or 0) + 1
		ctx.bus:emit("compact/stage", { stage = "local", phase = "candidate", messages = cut - 1 })
		local prev_text, instruction = cand.prev_text, cand.instruction
		local summary_prefix, summary_units, summary_history =
			cand.summary_prefix, cand.summary_units, cand.summary_history
		local total_units = #summary_units
		local summary, dropped, kind
		-- Matching indices alone is insufficient if a plugin mutates a message in place.
		-- If the input cannot be encoded, skip caching rather than guessing equality.
		local hash_ok, input_hash = pcall(function()
			return mare.crypto.sha256(mare.json.encode({
				prefix = summary_prefix,
				history = summary_history,
				turn = turn,
				instruction = instruction,
			}))
		end)
		local cached = st.local_cache
		local same = hash_ok
			and cached
			and cached.input_hash == input_hash
			and cached.cut == cut
			and cached.start == start
			and cached.history_end == history_end
			and cached.mid_turn == mid_turn
			and cached.instruction == instruction
			and #cached.snapshot == #snapshot
		if same then
			for i, m in ipairs(snapshot) do
				if cached.snapshot[i] ~= m then
					same = false
					break
				end
			end
		end
		local recorded_legs, main_leg, turn_leg = {}, nil, nil
		if same then
			summary, dropped = cached.summary, cached.dropped
			recorded_legs = cached.recorded_legs or {}
			prev_text = cached.prev_text
			main_leg = cached.has_main_leg and true or nil
		else
			if S.prepared then
				S.prepared.length_cap_record = nil
				S.prepared.last_summary_attempt = nil
			end
			for _, leg in ipairs(cand.legs) do
				if leg.name == "main" then
					main_leg = leg
				elseif leg.name == "turn" then
					turn_leg = leg
				end
			end
			if main_leg then
				summary, dropped, kind = summarize(main_leg.prefix, main_leg.units, main_leg.instruction, main_leg.opts)
				if S.prepared and S.prepared.last_summary_attempt then
					recorded_legs[#recorded_legs + 1] = {
						name = "main",
						attempt = S.prepared.last_summary_attempt,
					}
					S.prepared.last_summary_attempt = nil
				end
				if not summary then
					if kind == "length" and S.prepared and #recorded_legs > 0 then
						S.prepared.length_cap_record = {
							attempt = attempt,
							legs = recorded_legs,
							prior_tiers = S.prepared.prior_tiers,
						}
					end
					if kind == "nonshrinking" then
						if attempt < 3 and cut <= #msgs then
							if S.prepared and #recorded_legs > 0 then
								local prior = S.prepared.prior_tiers or {}
								prior[attempt] = {
									attempt = attempt,
									legs = recorded_legs,
								}
								S.prepared.prior_tiers = prior
							end
							st.local_attempt = attempt + 1
							return nil, nil, "retry"
						end
						st.exhausted = true
					end
					return failed(dropped, kind)
				end
			elseif prev_text then
				summary = prev_text
			end
			if turn_leg then
				-- the /compact focus applies to the turn prefix too; defer convergence to the
				-- outer candidate check so a short split-turn slice does not abort a converging run
				local p, e, k = summarize(turn_leg.prefix, turn_leg.units, turn_leg.instruction, turn_leg.opts)
				if S.prepared and S.prepared.last_summary_attempt then
					recorded_legs[#recorded_legs + 1] = {
						name = "turn",
						attempt = S.prepared.last_summary_attempt,
					}
					S.prepared.last_summary_attempt = nil
				end
				if not p then
					if k == "length" and S.prepared and #recorded_legs > 0 then
						S.prepared.length_cap_record = {
							attempt = attempt,
							prev_text = (not main_leg) and prev_text or nil,
							legs = recorded_legs,
							prior_tiers = S.prepared.prior_tiers,
						}
					end
					return failed(e, k)
				end
				summary = (summary and (summary .. "\n\n---\n\n") or "") .. "**Turn context (split turn):**\n\n" .. p
			end
		end
		if not summary then
			return false, "summarization failed"
		end
		-- the history changed while summarizing (e.g. the user stepped in) → discard
		local now = D.messages()
		if #now ~= #snapshot then
			return false, "the conversation changed during compaction; result discarded"
		end
		for i, m in ipairs(snapshot) do
			if now[i] ~= m then
				return false, "the conversation changed during compaction; result discarded"
			end
		end
		if snapshot_hash_ok then
			local now_hash_ok, now_hash = pcall(function()
				return mare.crypto.sha256(mare.json.encode(now))
			end)
			if not now_hash_ok or now_hash ~= snapshot_hash then
				return false, "the conversation changed during compaction; result discarded"
			end
		end
		st.local_cache = {
			input_hash = hash_ok and input_hash or nil,
			cut = cut,
			start = start,
			history_end = history_end,
			mid_turn = mid_turn,
			instruction = instruction,
			snapshot = snapshot,
			summary = summary,
			dropped = dropped,
			recorded_legs = recorded_legs,
			prev_text = prev_text,
			has_main_leg = main_leg ~= nil,
		}

		local summarized = {}
		for i = start, cut - 1 do
			summarized[#summarized + 1] = msgs[i]
		end
		local files = track_files(summarized, prev and prev.details)
		local full = summary
		-- lossy degradation: say which oldest messages were left out
		local dropped_range
		if dropped and #dropped > 0 then
			local first, last = dropped[1][1], dropped[#dropped][#dropped[#dropped]]
			local n = 0
			for _, u in ipairs(dropped) do
				n = n + #u
			end
			dropped_range = { from = id_of(first), to = id_of(last), messages = n, units = #dropped, of = total_units }
			full = full
				.. ("\n\n_Note: the earliest %d message(s)%s did not fit in the summary request and are not in this summary; the originals are in the session log — read them back with `read` or /tree._"):format(
					n,
					(dropped_range.from and dropped_range.to)
							and (" (entries %s … %s)"):format(dropped_range.from, dropped_range.to)
						or ""
				)
			if mare.ui.connected() then
				ui.notify(
					("Compaction: the earliest %d message(s) didn't fit and were left out of the summary (still in the session log)"):format(
						n
					),
					"warning"
				)
			end
		end
		-- Include the live todo list (not the model's paraphrase of it) and recovery footer first
		-- so we can budget rendered file lists against the actual remaining token headroom while
		-- retaining the full cumulative lists in `details` / the session log.
		local tail_sections = ""
		local TODO_MARK = { pending = "[ ]", in_progress = "[~]", completed = "[x]" }
		local todo = S.svc.todo
		if todo and type(todo.snapshot) == "function" then
			local ok, snap = pcall(todo.snapshot, todo)
			if ok and type(snap) == "table" and type(snap.todos) == "table" and #snap.todos > 0 then
				local lines = {}
				if type(snap.explanation) == "string" and snap.explanation:find("%S") then
					lines[#lines + 1] = snap.explanation
				end
				for _, item in ipairs(snap.todos) do
					if type(item) == "table" and type(item.content) == "string" and item.content:find("%S") then
						lines[#lines + 1] = ("- %s %s"):format(TODO_MARK[item.status] or "[ ]", item.content)
					end
				end
				if #lines > 0 then
					tail_sections = tail_sections .. "\n\n## Current Todo List\n" .. table.concat(lines, "\n")
				end
			end
		end
		tail_sections = tail_sections .. recovery_footer(summarized[1] or prev, summarized[#summarized] or prev)

		local kept = {}
		for i = cut, #msgs do
			kept[#kept + 1] = msgs[i]
		end
		local tokens_before = estimate(msgs)
		local kept_tokens = estimate(kept)
		local function wrap_summary(read_part, mod_part)
			return wrap_summary_text(full .. read_part .. mod_part .. tail_sections)
		end
		local base_summary_tokens = msg_tokens({ content = { { type = "text", text = wrap_summary("", "") } } })
		local target_cap = math.floor(D.threshold() * 0.9) - D.overhead() - kept_tokens
		local planned_user_budget = attempt == 3 and math.max(0, target_cap - base_summary_tokens)
			or math.floor(retain(cfg.recent_user_tokens) * scale)
		local planned_users = preserve_users(msgs, start, cut, planned_user_budget, attempt == 3 and 1 or nil)
		local planned_user_tokens = estimate(planned_users)
		local target_room = target_cap - planned_user_tokens - base_summary_tokens
		local shrink_room = plan.force_portable_remote and math.huge
			or (tokens_before - 1 - kept_tokens - planned_user_tokens - base_summary_tokens)
		local MAX_FILE_LIST_TOKENS = 1000
		local file_budget = math.max(0, math.min(MAX_FILE_LIST_TOKENS, target_room, shrink_room))
		local MAX_RENDERED_READ_FILES = 25
		local MAX_RENDERED_MODIFIED_FILES = 40
		local function format_file_list(tag, items, omitted)
			local lines = {}
			for i = 1, #items do
				lines[i] = items[i]
			end
			table.sort(lines)
			if omitted > 0 then
				lines[#lines + 1] = ("... and %d earlier path(s) (see session log)"):format(omitted)
			end
			if #lines == 0 then
				return ""
			end
			return ("\n\n<%s>\n%s\n</%s>"):format(tag, table.concat(lines, "\n"), tag)
		end
		local function render_file_list(tag, list, count_limit, max_total_tokens, combine)
			if #list == 0 then
				return "", base_summary_tokens
			end
			local base_tokens = msg_tokens({ content = { { type = "text", text = combine("") } } })
			if max_total_tokens <= base_tokens then
				return "", base_tokens
			end
			if #list <= count_limit then
				local all_rendered = format_file_list(tag, list, 0)
				local all_tokens = msg_tokens({ content = { { type = "text", text = combine(all_rendered) } } })
				if all_tokens <= max_total_tokens then
					return all_rendered, all_tokens
				end
			end
			local selected = {}
			for i = #list, 1, -1 do
				if #selected >= count_limit then
					break
				end
				selected[#selected + 1] = list[i]
				local candidate_text = format_file_list(tag, selected, #list - #selected)
				if
					msg_tokens({ content = { { type = "text", text = combine(candidate_text) } } }) > max_total_tokens
				then
					selected[#selected] = nil
				end
			end
			local rendered = format_file_list(tag, selected, #list - #selected)
			local total_tokens = msg_tokens({ content = { { type = "text", text = combine(rendered) } } })
			if total_tokens <= max_total_tokens then
				return rendered, total_tokens
			end
			return "", base_tokens
		end
		local max_summary_tokens = base_summary_tokens + file_budget
		local read_reserve = 0
		if #files.read_files > 0 and #files.modified_files > 0 and file_budget > 0 then
			local _, probe_tokens = render_file_list(
				"read-files",
				files.read_files,
				MAX_RENDERED_READ_FILES,
				base_summary_tokens + math.floor(file_budget * 0.35),
				function(part)
					return wrap_summary(part, "")
				end
			)
			read_reserve = math.max(0, probe_tokens - base_summary_tokens)
		end
		local mod_rendered = render_file_list(
			"modified-files",
			files.modified_files,
			MAX_RENDERED_MODIFIED_FILES,
			max_summary_tokens - read_reserve,
			function(part)
				return wrap_summary("", part)
			end
		)
		local read_rendered = render_file_list(
			"read-files",
			files.read_files,
			MAX_RENDERED_READ_FILES,
			max_summary_tokens,
			function(part)
				return wrap_summary(part, mod_rendered)
			end
		)
		full = full .. read_rendered .. mod_rendered .. tail_sections
		local wrapped = wrap_summary_text(full)
		-- The last tier may discard the tail, but never the latest user message: retain
		-- as much of it as fits after the fixed overhead and the actual summary.
		local user_budget = math.floor(retain(cfg.recent_user_tokens) * scale)
		if attempt == 3 then
			user_budget = math.max(
				0,
				math.floor(
					D.threshold() * 0.9
						- D.overhead()
						- estimate(kept)
						- msg_tokens({ content = { { type = "text", text = wrapped } } })
				)
			)
		end
		local preserved = preserve_users(msgs, start, cut, user_budget, attempt == 3 and 1 or nil)
		if attempt == 3 and #preserved == 0 then
			for i = 1, cut - 1 do
				if msgs[i].role == "user" and not msgs[i].compaction and not msgs[i].context_disclosure then
					st.exhausted = true
					return false, "no room to preserve the latest user message below the target"
				end
			end
		end
		local candidate = estimate(preserved)
			+ msg_tokens({ content = { { type = "text", text = wrapped } } })
			+ estimate(kept)
		if
			(not plan.force_portable_remote and candidate >= tokens_before)
			or candidate + D.overhead() > D.threshold() * 0.9
		then
			if
				cut > #msgs
				and candidate >= tokens_before
				and msg_tokens({ content = { { type = "text", text = wrapped } } })
						+ estimate(minimal_users(msgs, start, cut))
					>= tokens_before
			then
				st.exhausted = true
				return false, "summary cannot reduce the context even with minimal retained user text"
			end
			if attempt < 3 then
				if S.prepared and #recorded_legs > 0 then
					local prior = S.prepared.prior_tiers or {}
					prior[attempt] = {
						attempt = attempt,
						prev_text = (not main_leg) and prev_text or nil,
						legs = recorded_legs,
						non_kept_tokens = estimate(preserved)
							+ msg_tokens({ content = { { type = "text", text = wrapped } } }),
					}
					S.prepared.prior_tiers = prior
				end
				st.local_attempt = attempt + 1
				return nil, nil, "retry"
			end
			st.exhausted = true
			return false,
				("summary is not smaller than the replaced context or leaves it above the target after %d attempts (messages %d → %d; overhead %d; threshold %d)"):format(
					st.local_candidates or 0,
					tokens_before,
					candidate,
					D.overhead(),
					D.threshold()
				)
		end
		if D.S.token:is_cancelled() then
			st.stop = "compaction cancelled"
			return false, st.stop
		end
		local details = files
		details.dropped = dropped_range
		details.raw_summary = summary
		local total_before, total_after, token_basis = D.commit.record_counts(st, tokens_before, candidate)
		local new, cerr = commit(full, kept, total_before, details, {
			method = "local",
			range = { summarized[1] or prev, summarized[#summarized] or prev },
			preserved = preserved,
			dropped = dropped_range,
			tokens_after = total_after,
			token_basis = token_basis,
		})
		if not new then
			st.stop = cerr -- a persistence failure stops the compaction
			return false, cerr
		end
		st.summary, st.split, st.mid_turn = full, split, mid_turn or nil
		return true
	end

	--- local: choose a retention tier, request a summary, then validate before commit.
	function stage_impl.local_(st)
		if S.prepared then
			S.prepared.prior_tiers = {}
			S.prepared.length_cap_record = nil
		end
		local first_cand = nil
		if
			st.reason == "auto"
			and S.length_cap_key
			and st.local_attempt == nil
			and (st.instructions or "") == ""
			and st.cached_prefix_snapshot == nil
		then
			local matched
			matched, first_cand = matches_length_cap(S.length_cap_key)
			if matched then
				st.length_suppressed = true
				return false, "summary skipped: input and cap unchanged"
			end
			S.length_cap_key = nil
		end
		while true do
			local ok, err, action = local_candidate(st, first_cand)
			first_cand = nil
			if action ~= "retry" and action ~= "restart" then
				return ok, err
			end
		end
	end
end
