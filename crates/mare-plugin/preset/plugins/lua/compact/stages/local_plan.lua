-- compact.stages.local_plan: retention-tier planning for the local summary stage: the preserved
-- user messages and the pure, side-effect-free candidate selection and summary-input construction.
-- Loaded by compact.stages.local_summary; part of the lazy `compact.stages` module.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local wrap_summary_text = require("mare_lib").compaction_summary_wrap
	local msg_tokens, estimate = D.msg_tokens, D.estimate
	local P = D.prompts
	local SYSTEM, SUMMARIZE, UPDATE, TURN_PREFIX = P.SYSTEM, P.SUMMARIZE, P.UPDATE, P.TURN_PREFIX
	local Z = D.summarize
	local text_of, cp_head, units_of, repair_tool_order = Z.text_of, Z.cp_head, Z.units_of, Z.repair_tool_order
	local cut_point, turn_start = D.cut.cut_point, D.cut.turn_start
	local strip_summary = D.commit.strip_summary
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
		-- A held background summary (`st.fixed_cut`: the first message it does not cover) keeps the
		-- tail from its cut on instead, as it is.
		local fixed_cut = nil
		if st.fixed_cut then
			for i, m in ipairs(msgs) do
				if m == st.fixed_cut then
					fixed_cut = i
					break
				end
			end
			if not fixed_cut then
				return nil, "nothing to compact"
			end
		end
		local mid_turn = not fixed_cut
			and (st.reason ~= "manual" or st.in_turn == true)
			and msgs[#msgs].role == "tool_result"
			and ctx.agent.activity ~= nil
			and ctx.agent:activity().busy == true
		local attempt = st.local_attempt or 1
		local scale = attempt == 1 and 1 or (attempt == 2 and 0.5 or 0)
		local cut = fixed_cut
			or (mid_turn or scale == 0) and #msgs + 1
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
		-- a fixed cut is a single leg, the start of its turn included: the request stays a prefix of
		-- the conversation's, which the provider has cached
		local split = not st.fixed_cut and cut <= #msgs and not mid_turn and msgs[cut].role ~= "user"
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

	--- identity of a candidate's summary input; nil when it can't be encoded
	local function input_hash(cand)
		local ok, hash = pcall(function()
			return mare.crypto.sha256(mare.json.encode({
				prefix = cand.summary_prefix,
				history = cand.summary_history,
				turn = cand.turn,
				instruction = cand.instruction,
			}))
		end)
		return ok and hash or nil
	end

	return {
		input_hash = input_hash,
		image_count = image_count,
		retain = retain,
		preserve_users = preserve_users,
		minimal_users = minimal_users,
		plan_candidate = plan_candidate,
		prepare_candidate = prepare_candidate,
	}
end
