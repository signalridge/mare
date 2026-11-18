-- compact.stages.summarize: message text helpers, summary requests, protocol units and the
-- budgeted summarize loop; part of the lazy `compact.stages` module (lua/compact/stages.lua),
-- loaded at the start of its factory, i.e. on the first compaction (SPEC §3.2.1).
return function(D)
	local ctx, cfg, S = D.ctx, D.cfg, D.S
	local tokens, msg_tokens, estimate, budgets = D.tokens, D.msg_tokens, D.estimate, D.budgets
	local SYSTEM = D.prompts.SYSTEM

	local function text_of(m)
		local parts = {}
		for _, b in ipairs(m.content or {}) do
			if b.type == "text" then
				parts[#parts + 1] = b.text
			end
		end
		return table.concat(parts, "\n")
	end
	--- first / last `n` code points of `s` (never splits a UTF-8 sequence; bytes when invalid)
	local function cp_len(s)
		return utf8.len(s) or #s
	end
	local function cp_head(s, n)
		return mare.text.cut(s, n, { unit = "chars" })
	end
	local function cp_tail(s, n)
		return mare.text.cut(s, n, { keep = "tail", unit = "chars" })
	end
	local function id_of(m)
		return S.svc.session and S.svc.session:id_of(D.original(m)) or nil
	end
	local function session_path()
		return S.svc.session and S.svc.session:info().path or nil
	end

	-- ---- summary requests ---------------------------------------------------------------

	-- A switch summarizes with its committed source; a configured helper may itself have
	-- too small a window. Other compactions keep the configured summary-model policy.
	local function summary_model()
		return not S.target_model and cfg.summary_model and ctx.llm:resolve(cfg.summary_model) or ctx.llm:current()
	end

	--- one summary request; checks the result (empty / truncated / longer than its input, dsh)
	local function request(req, input_tokens)
		req.model = req.model or summary_model()
		req.purpose = "compact" -- llm/usage: counted apart from the conversation
		req.cancel = S.token
		req.cache = "read" -- reuse the prompt cache, don't write it (pi)
		req.session_id = S.svc.session and S.svc.session:info().id or nil
		local res = ctx.llm:complete(req)
		if res.stop_reason == "aborted" then
			return nil, "compaction cancelled", "cancelled"
		end
		if res.stop_reason == "error" then
			local kind = res.error_kind
			if kind == "retry_delay_too_long" and res.original_error_kind then
				kind = res.original_error_kind
			end
			return nil, res.error or "summarization failed", kind, res.fallback_worthy
		end
		if res.stop_reason == "length" then
			return nil, "summary hit the token cap and is incomplete"
		end
		-- a filtered answer is a refusal, whatever text came with it: never a summary
		if res.stop_reason == "filtered" then
			return nil, "the summary was filtered by the provider", "policy"
		end
		for _, b in ipairs(res.content or {}) do
			if b.type == "tool_call" then
				return nil, "the summarizer called a tool", "tool_call"
			end
		end
		local text = ctx.llm:text_of(res)
		if not text or not text:find("%S") then
			return nil, "summary came back empty"
		end
		if input_tokens and input_tokens >= 2000 and tokens(text) > input_tokens then
			return nil, "summary is longer than what it summarizes"
		end
		return text
	end

	--- protocol units (Codex context_manager/history.rs `remove_first_item` +
	--- `remove_corresponding_for`): an assistant message with tool calls and the results of those
	--- calls form one unit — dropped together, never apart
	local function units_of(msgs)
		local units, i = {}, 1
		while i <= #msgs do
			local m = msgs[i]
			local u, j = { m }, i + 1
			if m.role == "assistant" then
				local ids = {}
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" and b.id then
						ids[b.id] = true
					end
				end
				while j <= #msgs and msgs[j].role == "tool_result" and ids[msgs[j].tool_call_id or ""] do
					u[#u + 1] = msgs[j]
					j = j + 1
				end
			end
			units[#units + 1] = u
			i = j
		end
		return units
	end
	--- flatten units into messages, checking call/result pairing first: a result whose call
	--- isn't in the request is removed (the API rejects it)
	local function flatten(units)
		local out, calls = {}, {}
		for _, u in ipairs(units) do
			for _, m in ipairs(u) do
				if m.role == "assistant" then
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" and b.id then
							calls[b.id] = true
						end
					end
					out[#out + 1] = m
				elseif m.role == "tool_result" then
					if calls[m.tool_call_id or ""] then
						out[#out + 1] = m
					end
				else
					out[#out + 1] = m
				end
			end
		end
		return out
	end

	--- A tool call without a result cannot be replayed as valid provider history. Fail rather
	--- than sending an incomplete request or silently removing content from the summary.
	local function missing_result(msgs)
		local calls, results = {}, {}
		for _, m in ipairs(msgs) do
			if m.role == "assistant" then
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" then
						if type(b.id) ~= "string" or b.id == "" then
							return "<missing id>"
						end
						calls[b.id] = true
					end
				end
			elseif m.role == "tool_result" and m.tool_call_id then
				results[m.tool_call_id] = true
			end
		end
		for id in pairs(calls) do
			if not results[id] then
				return id
			end
		end
	end

	-- pi utils.ts TOOL_RESULT_MAX_CHARS: a summary request that doesn't fit first cuts each tool
	-- result (in the request copy only) to this many characters, then drops oldest units
	local SUMMARY_TOOL_RESULT_CHARS = 2000
	local function trim_result(m)
		if m.role ~= "tool_result" then
			return m
		end
		local content, cut = {}, false
		for i, b in ipairs(m.content or {}) do
			if b.type == "text" and cp_len(b.text or "") > SUMMARY_TOOL_RESULT_CHARS then
				content[i] = {
					type = "text",
					text = cp_head(b.text, SUMMARY_TOOL_RESULT_CHARS)
						.. ("\n\n[... %d more characters truncated]"):format(cp_len(b.text) - SUMMARY_TOOL_RESULT_CHARS),
				}
				cut = true
			else
				content[i] = b
			end
		end
		if not cut then
			return m
		end
		local c = table.copy(m)
		c.content = content
		return c
	end

	local FALLBACK_KINDS = {
		context_overflow = true,
		too_large = true,
		payload_too_large = true,
		rate_limit = true,
		quota = true,
		usage_limit = true,
	}

	local function summarize_with_model(model, prefix, units_in, instruction, allow_fallback)
		local b, berr = budgets(model)
		if not b then
			return nil, berr, "context_overflow"
		end
		local units = {}
		for i, u in ipairs(units_in) do
			units[i] = u
		end
		local out_cap = math.min(cfg.summary_max_tokens or b.headroom, model.max_output or b.headroom)
		local input_budget = b.window - out_cap
		-- a single message larger than the window can't be summarized: fail, replace nothing
		for _, u in ipairs(units) do
			for _, m in ipairs(u) do
				local t = msg_tokens(trim_result(m))
				if t > input_budget then
					return nil,
						("message %s is %d tokens; the summary model's window allows %d — nothing replaced"):format(
							id_of(m) or ("(" .. m.role .. ")"),
							t,
							input_budget
						),
						"too_large"
				end
			end
		end
		local system = S.svc.context and S.svc.context:system_prompt(model) or SYSTEM
		local tools = S.svc.tools and S.svc.tools:definitions(model) or {}
		local instr = { role = "user", content = { { type = "text", text = instruction } } }
		local dropped, without_tools, trimmed = {}, false, false
		while true do
			local msgs = table.copy(prefix)
			for _, m in ipairs(flatten(units)) do
				msgs[#msgs + 1] = trimmed and trim_result(m) or m
			end
			local missing = missing_result(msgs)
			if missing then
				return nil, "summary request has a tool call without a result: " .. tostring(missing), "invalid_history"
			end
			msgs[#msgs + 1] = instr
			local extra = tokens(system or "") + (#tools > 0 and tokens(tools) or 0)
			local need = estimate(msgs) + extra
			local s, err, kind, worthy
			if need > input_budget then
				kind = "context_overflow"
				err = "the summary request is longer than the window"
			else
				s, err, kind, worthy = request({
					model = model,
					system = system,
					tools = tools,
					tool_choice = "none",
					max_tokens = out_cap,
					no_fallback = allow_fallback or nil,
					messages = msgs,
				}, need - extra)
			end
			if s then
				return s, dropped
			end
			if kind == "tool_call" and #tools > 0 and not without_tools then
				tools, without_tools = {}, true
			elseif allow_fallback and (FALLBACK_KINDS[kind] or worthy) then
				-- `no_fallback` held back `fallback_models`; the current model's attempt has them
				return nil, err, kind, true
			else
				local trimmable = false
				if kind == "context_overflow" and not trimmed then
					for _, m in ipairs(flatten(units)) do
						trimmable = trimmable or trim_result(m) ~= m
					end
				end
				if trimmable then
					trimmed = true
				elseif kind == "context_overflow" and #units > 0 then
					dropped[#dropped + 1] = table.remove(units, 1)
				else
					return nil, err, kind
				end
			end
		end
	end

	--- Summarize `units` (pi incremental summary, dsh cache-friendly replay): the request replays
	--- the current system prompt, tool declarations and the protected prefix (earlier summary,
	--- preserved user messages) followed by the units, with the instruction as the last user
	--- message; tool_choice = none (once more without tools if the model still calls one). Too
	--- long → cut every tool result to 2000 characters (pi), then drop the oldest unit and retry
	--- (Codex compact.rs:310-316); `prefix` is never dropped. If a configured summary model
	--- fails due to window or limit/quota — or an error `fallback_models` answer (overloaded, missing
	--- model) — retry once with the current model, whose request may still use `fallback_models`:
	--- summary model → current model → fallback_models (never on policy refusal or cancellation;
	--- usage is recorded for every attempt). Returns summary, dropped
	--- (units) | nil, err, kind.
	local function summarize(prefix, units, instruction)
		local current = ctx.llm:current()
		local primary = summary_model()
		local can_fallback = current ~= nil and primary ~= nil and primary.ref ~= current.ref
		local s, dropped, kind, handoff = summarize_with_model(primary, prefix, units, instruction, can_fallback)
		if s then
			return s, dropped
		end
		if can_fallback and (FALLBACK_KINDS[kind] or handoff) and not (S.token and S.token:is_cancelled()) then
			mare.log(
				"warn",
				("summary model %s failed (%s); retrying with current model %s"):format(
					primary.ref,
					kind or tostring(dropped),
					current.ref
				)
			)
			local s2, dropped2, kind2 = summarize_with_model(current, prefix, units, instruction, false)
			if s2 then
				return s2, dropped2
			end
			dropped, kind = dropped2, kind2
		end
		local alt =
			ctx.bus:waterfall("compact/summary-error", { error = dropped, kind = kind, messages = flatten(units) })
		if type(alt) == "table" and type(alt.summary) == "string" and alt.summary:find("%S") then
			return alt.summary, {}
		end
		return nil, dropped, kind
	end

	return {
		text_of = text_of,
		cp_len = cp_len,
		cp_head = cp_head,
		cp_tail = cp_tail,
		id_of = id_of,
		session_path = session_path,
		units_of = units_of,
		summarize = summarize,
	}
end
