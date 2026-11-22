-- session.rewind: abandoned-branch summaries, /undo's rewind helpers and
-- session:rewind_conversation (only with the commands plugin);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session
	local new_id, add = D.store.new_id, D.store.add
	local path_to, context_for, ensure_full, abandoned_messages =
		D.history.path_to, D.history.context_for, D.history.ensure_full, D.history.abandoned_messages
	local touched_paths = D.snapshots.touched_paths
	local msg_text, own_prompt, relative_time = D.pickers.msg_text, D.pickers.own_prompt, D.pickers.relative_time

	local BRANCH_PROMPT = "The messages above are a branch of the conversation that the user is abandoning "
		.. "to continue from an earlier point. Summarize in a few bullet points what was tried, what was learned "
		.. "and what failed, so the new branch can benefit. Preserve exact file paths and error messages. Output only the summary."

	--- pi branch_summary: carry a short summary of the abandoned branch onto the new one.
	--- The summary goes through the compact service (`run` with `summarize_only`: the same
	--- budget and oldest-first protocol-unit dropping, SPEC §5.5.1 part four) when present.
	--- opts: {instructions = extra text for the prompt (the "custom prompt" choice),
	--- cancelled = fun(): true once the user pressed Esc — the summary is then dropped}
	local function summarize_branch(msgs, from_id, opts)
		opts = opts or {}
		local owner = S.id
		if not D.follow.llm() then
			return nil, "llm service unavailable"
		end
		local prompt = BRANCH_PROMPT
		if opts.instructions and opts.instructions ~= "" then
			prompt = prompt .. "\n\nAdditional instructions from the user: " .. opts.instructions
		end
		if mare.ui.connected() then
			mare.ui.working("Summarizing abandoned branch")
		end
		local K = D.follow.compact()
		local summary, ferr
		if K and K.run then
			-- the compact service's budget and oldest-first protocol-unit dropping
			local ok_s, res = pcall(K.run, K, prompt, { summarize_only = true, messages = msgs })
			if ok_s and type(res) == "table" and res.summary ~= nil then
				summary = res.summary
				if (res.dropped or 0) > 0 then
					summary = summary
						.. ("\n\n_Note: the oldest %d message unit(s) did not fit in this summary; the originals are in the session log and can be recovered with /tree (source branch: %s)._"):format(
							res.dropped,
							tostring(from_id)
						)
					if mare.ui.connected() then
						ui.notify(
							("Branch summary: the %d oldest message unit(s) didn't fit the summary budget"):format(
								res.dropped
							),
							"info"
						)
					end
				end
			else
				local kind = type(res) == "table" and res.data and res.data.kind or nil
				ferr = kind == "cancelled" and "compaction cancelled"
					or (type(res) == "table" and res.message or tostring(res))
			end
		else
			local parts = {}
			for _, m in ipairs(msgs) do
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" then
						parts[#parts + 1] = ("[%s]: %s"):format(m.role, b.text)
					elseif b.type == "tool_call" then
						parts[#parts + 1] = ("[%s tool call]: %s %s"):format(
							m.role,
							b.name,
							mare.json.encode(b.arguments or {})
						)
					end
				end
			end
			local res = D.follow.llm():complete({
				purpose = "branch_summary",
				system = "You summarize coding session branches precisely.",
				messages = {
					{
						role = "user",
						content = {
							{
								type = "text",
								text = "<conversation>\n"
									.. table.concat(parts, "\n\n")
									.. "\n</conversation>\n\n"
									.. prompt,
							},
						},
					},
				},
				tools = {},
				cache = false,
			})
			if res.stop_reason == "error" then
				ferr = tostring(res.error)
			else
				summary = D.follow.llm():text_of(res)
			end
		end
		if mare.ui.connected() then
			mare.ui.working(nil)
		end
		if S.id ~= owner or ferr == "compaction cancelled" then
			return nil, ferr or "session changed"
		end
		if opts.cancelled and opts.cancelled() then
			return nil, "compaction cancelled"
		end
		if not summary then
			local msg = tostring(ferr or "branch summary failed")
			ui.notify("Branch summary failed: " .. msg, "warning")
			return nil, msg
		end
		if summary == "" then
			return true
		end
		-- its own entry (pi branch_summary): where it came from and the files it touched,
		-- accumulated from earlier branch summaries on the abandoned path
		local files, seen = {}, {}
		for _, m in ipairs(msgs) do
			for _, f in ipairs(m.files or {}) do
				if not seen[f] then
					seen[f] = true
					files[#files + 1] = f
				end
			end
		end
		for _, m in ipairs(msgs) do
			for _, b in ipairs(m.content or {}) do
				if b.type == "tool_call" then
					for _, f in ipairs(touched_paths(b)) do
						if not seen[f] then
							seen[f] = true
							files[#files + 1] = f
						end
					end
				end
			end
		end
		local id = new_id()
		local ok, err = add({
			type = "branch_summary",
			id = id,
			parent = S.leaf,
			from_id = from_id,
			summary = summary,
			files = files,
			timestamp = mare.task.now(),
		})
		if not ok then
			S.entries[id] = nil
			local msg = tostring(err or "branch summary not saved")
			ui.notify("Branch summary not saved: " .. msg, "warning")
			return nil, msg
		end
		S.leaf = id
		ctx.agent:set_messages(context_for(S.leaf))
		return true
	end

	local user_text = msg_text

	--- when an entry was written (older entries may have no time)
	local function when(e)
		local t = e.timestamp or (e.message and e.message.timestamp)
		return type(t) == "number" and relative_time(t) or ""
	end

	-- /undo [count]: rewind the conversation — go back to before one of your recent prompts
	-- (a /tree branch: the original messages stay in the tree) and put its text back in the
	-- editor unless a draft is there (Kimi /undo, Codex Esc-Esc backtrack). Files are not
	-- touched: /rewind (the `changes` plugin) restores files.
	local function rewind_to(e)
		local ok, err = session.set_leaf(session, ctx, e.parent)
		if not ok then
			ui.notify("Not rewound: " .. tostring(err), "warning")
			return false
		end
		ui.set_editor(user_text(e.message), { keep_draft = true })
		return true
	end
	--- your prompts on the complete current path (oldest first)
	local function undoable()
		ensure_full()
		local list = {}
		for _, e in ipairs(path_to(S.leaf)) do
			if e.type == "message" and own_prompt(e.message) then
				list[#list + 1] = e
			end
		end
		return list
	end
	--- rewind_conversation(before, {text?, summarize?}) -> true | nil, err: move the leaf back
	--- to `before` (an entry id, false = the start), put `text` in the input unless a draft
	--- is there, and with `summarize` carry a summary of what was left onto the new
	--- position — /rewind's "files and conversation" and "summarize from here"
	--- (Claude Code). Refused while a turn runs.
	function session.rewind_conversation(_, caller, before, opts)
		opts = opts or {}
		if ctx.agent:activity().busy then
			return nil, "a turn is running — interrupt it first"
		end
		ensure_full()
		local target = before or nil
		local abandoned = abandoned_messages(target)
		local from_leaf = S.leaf
		if target ~= S.leaf then
			local ok, err = session.set_leaf(session, caller, target)
			if not ok then
				return nil, err
			end
		end
		if opts.text then
			ui.set_editor(opts.text, { keep_draft = true })
		end
		if opts.summarize and #abandoned > 0 then
			local sok, serr = summarize_branch(abandoned, from_leaf, {})
			if not sok then
				local reason = tostring(serr or "branch summary failed")
				return nil,
					"rewound, but branch summary failed: " .. reason,
					{
						rewound = true,
						leaf = S.leaf,
						summarize_error = reason,
					}
			end
		end
		return true
	end

	return {
		summarize_branch = summarize_branch,
		user_text = user_text,
		when = when,
		rewind_to = rewind_to,
		undoable = undoable,
	}
end
