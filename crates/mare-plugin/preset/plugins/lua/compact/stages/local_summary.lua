-- compact.stages.local_summary: preserved user messages and the local (structured summary)
-- stage, stored into the shared stage table; part of the lazy `compact.stages` module (lua/compact/stages.lua),
-- loaded at the start of its factory, i.e. on the first compaction (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local tokens, msg_tokens, estimate = D.tokens, D.msg_tokens, D.estimate
	local P = D.prompts
	local SYSTEM, SUMMARIZE, UPDATE, TURN_PREFIX = P.SYSTEM, P.SUMMARIZE, P.UPDATE, P.TURN_PREFIX
	local Z = D.summarize
	local text_of, cp_head, id_of, units_of, summarize = Z.text_of, Z.cp_head, Z.id_of, Z.units_of, Z.summarize
	local cut_point, turn_start, track_files = D.cut.cut_point, D.cut.turn_start, D.cut.track_files
	local persist_projection, offload_plan, stage_impl = D.persist_projection, D.offload_plan, D.stage_impl
	local commit, strip_summary, recovery_footer = D.commit.commit, D.commit.strip_summary, D.commit.recovery_footer

	--- a verbatim-retention budget (keep_recent_tokens, recent_user_tokens) capped at
	--- retain_ratio × the threshold (dsh config.ts:195 scales retention with the budget): what
	--- a summary keeps stays well below the trigger, so it isn't hit again right away
	local function retain(n)
		local limit = D.threshold()
		return limit and math.min(n, math.floor(limit * cfg.retain_ratio)) or n
	end

	--- user messages kept verbatim, newest first (Codex compact.rs:641-665): while within
	--- `budget` (recent_user_tokens, see retain); the one that doesn't fit is truncated to what is left, older ones
	--- live on in the summary only. Candidates are the user messages of the summarized range
	--- and those an earlier compaction kept (Codex compact.rs:526-545 collects every user
	--- message of the history), so a second compaction doesn't lose them.
	local function preserve_users(msgs, start, cut, budget)
		local cands = {}
		for i = cut - 1, start, -1 do
			local m = msgs[i]
			if m.role == "user" and not m.compaction and not m.preserved then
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
					local text = text_of(m)
					local n = math.max(1, remaining * 3)
					local cut_text = cp_head(text, n)
					while #cut_text > 1 and tokens(cut_text) > remaining do
						n = n * 3 // 4
						cut_text = cp_head(text, n)
					end
					local c = table.copy(m)
					c.content = {
						{ type = "text", text = cut_text .. "\n[... truncated to fit the compacted context ...]" },
					}
					table.insert(preserved, 1, c)
					break
				end
			end
		end
		return preserved
	end

	--- local: incremental structured summary of everything before the cut point
	function stage_impl.local_(st)
		local msgs = ctx.agent:messages()
		if #msgs < 3 then
			return false, "nothing to compact"
		end
		-- mid-turn (Codex compact.rs InitialContextInjection::BeforeLastUserMessage): the agent is
		-- inside a turn, between its tool results and the next request. The model is trained to
		-- see the summary as the last item then, so nothing is kept after it: the whole turn goes
		-- into the summary and its prompt stays verbatim among the preserved user messages,
		-- before the summary. Codex re-inserts its initial context (instructions, environment)
		-- before the last user message; mare's (system prompt, AGENTS.md, skills, tools) is not
		-- part of the history but sent with every request, so it is in place already.
		local mid_turn = st.reason ~= "manual"
			and msgs[#msgs].role == "tool_result"
			and ctx.agent.busy ~= nil
			and ctx.agent:busy() == true
		local cut = mid_turn and #msgs + 1 or cut_point(msgs, retain(cfg.keep_recent_tokens))
		if not cut or cut <= 1 then
			return false, "nothing to compact"
		end
		local prev, start = nil, 1
		while start <= #msgs and (msgs[start].compaction or msgs[start].preserved) do
			if msgs[start].compaction then
				prev = msgs[start]
			end
			start = start + 1
		end
		-- nothing new since the last summary (e.g. /compact twice): no model call, and the kept
		-- user messages stay as they are (pi compaction.ts:901)
		if cut <= start then
			return false, "nothing to compact"
		end
		local split = not mid_turn and msgs[cut].role ~= "user"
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
		if #history == 0 and not turn then
			return false, "nothing to compact"
		end
		-- images inside the summarized range are written out first (never silently dropped)
		local omap, on, failed = offload_plan(msgs, 0, start, cut - 1)
		if failed > 0 then
			st.stop = ("failed to offload %d image(s) before summarizing"):format(failed)
			return false, st.stop
		end
		if on > 0 then
			local new, err = persist_projection(omap, on, "offload", msgs)
			if not new then
				st.stop = err or "failed to persist image offload"
				return false, st.stop
			end
			return stage_impl.local_(st) -- recompute on the offloaded context
		end

		local snapshot_len, snapshot_last = #msgs, msgs[#msgs]
		local focus = (st.instructions and st.instructions ~= "") and ("\n\nAdditional focus: " .. st.instructions)
			or ""
		-- the protected prefix: preserved user messages — replayed as is (prompt cache) and never
		-- dropped. The earlier summary goes in once, as <previous-summary> in the instruction (pi),
		-- not also as the compaction message; a provider-side (remote) one is only readable as
		-- that message, so it stays in the prefix and the request is a fresh summary
		local prefix = {}
		for i = 1, start - 1 do
			if not msgs[i].compaction or msgs[i].remote then
				prefix[#prefix + 1] = msgs[i]
			end
		end
		ctx:emit("compact/start", { messages = cut - 1 })
		local prev_text = prev and not prev.remote and strip_summary(prev.summary or text_of(prev)) or nil
		local instruction = SYSTEM
			.. "\n\n"
			.. (prev_text and ("<previous-summary>\n" .. prev_text .. "\n</previous-summary>\n\n" .. UPDATE) or SUMMARIZE)
			.. focus
		local units = units_of(history)
		local total_units = #units
		local summary, dropped, kind
		if #units > 0 or (prev and prev.remote) then
			summary, dropped, kind = summarize(prefix, units, instruction)
			if not summary then
				if kind == "cancelled" then
					st.stop = dropped
				end
				return false, dropped
			end
		elseif prev_text then
			summary = prev_text -- only a split turn is new: the previous summary carries over as is
		end
		if turn then
			-- the /compact focus applies to the turn prefix too (pi compaction.ts:1079)
			local p, e, k = summarize({}, units_of(turn), SYSTEM .. "\n\n" .. TURN_PREFIX .. focus)
			if not p then
				if k == "cancelled" then
					st.stop = e
				end
				return false, e
			end
			summary = (summary and (summary .. "\n\n---\n\n") or "") .. "**Turn context (split turn):**\n\n" .. p
		end
		if not summary then
			return false, "summarization failed"
		end
		-- Kimi: the history changed while summarizing (e.g. the user stepped in) → discard
		local now = ctx.agent:messages()
		if #now ~= snapshot_len or now[#now] ~= snapshot_last then
			return false, "the conversation changed during compaction; result discarded"
		end

		local summarized = {}
		for i = start, cut - 1 do
			summarized[#summarized + 1] = msgs[i]
		end
		local files = track_files(summarized, prev and prev.details)
		local full = summary
		-- lossy degradation (SPEC §5.5.1 part three): say which oldest messages were left out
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
		if #files.read_files > 0 then
			full = full .. "\n\n<read-files>\n" .. table.concat(files.read_files, "\n") .. "\n</read-files>"
		end
		if #files.modified_files > 0 then
			full = full .. "\n\n<modified-files>\n" .. table.concat(files.modified_files, "\n") .. "\n</modified-files>"
		end
		-- Kimi: the live todo list, not the model's paraphrase of it
		if ctx.todo and ctx.todo.render then
			local ok, t = pcall(ctx.todo.render, ctx.todo)
			if ok and type(t) == "string" and t:find("%S") then
				full = full .. "\n\n## Current Todo List\n" .. t
			end
		end
		full = full .. recovery_footer(summarized[1], summarized[#summarized])

		-- user messages of the summarized range kept verbatim (Codex order: before the summary)
		local preserved = preserve_users(msgs, start, cut, retain(cfg.recent_user_tokens))
		local kept = {}
		for i = cut, #msgs do
			kept[#kept + 1] = msgs[i]
		end
		local tokens_before = estimate(msgs)
		local details = files
		details.dropped = dropped_range
		local new, cerr = commit(full, kept, tokens_before, details, {
			method = "local",
			range = { summarized[1], summarized[#summarized] },
			preserved = preserved,
			dropped = dropped_range,
		})
		if not new then
			st.stop = cerr -- a persistence failure stops the compaction
			return false, cerr
		end
		st.summary, st.split, st.mid_turn = full, split, mid_turn or nil
		return true
	end
end
