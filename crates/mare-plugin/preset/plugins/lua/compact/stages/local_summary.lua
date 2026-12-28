-- compact.stages.local_summary: the local (structured summary) stage, stored into the shared
-- stage table; tier planning lives in compact.stages.local_plan. Part of the lazy `compact.stages`
-- module (lua/compact/stages.lua), loaded at the start of its factory, i.e. on the first compaction.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local S = D.S
	local wrap_summary_text = require("mare_lib").compaction_summary_wrap
	local msg_tokens, estimate = D.msg_tokens, D.estimate
	local Z = D.summarize
	local id_of, summarize = Z.id_of, Z.summarize
	local track_files = D.cut.track_files
	local persist_projection, offload_plan, stage_impl = D.persist_projection, D.offload_plan, D.stage_impl
	local commit, recovery_footer = D.commit.commit, D.commit.recovery_footer
	local L = require("compact.stages.local_plan")(D)
	local retain, preserve_users, minimal_users, prepare_candidate =
		L.retain, L.preserve_users, L.minimal_users, L.prepare_candidate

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
