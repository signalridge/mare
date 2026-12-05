-- compact.stages.summarize: message text helpers, summary requests, protocol units and the
-- budgeted summarize loop; part of the lazy `compact.stages` module (lua/compact/stages.lua),
-- loaded at the start of its factory, i.e. on the first compaction.
return function(D)
	local ctx, cfg, S = D.ctx, D.cfg, D.S
	local tokens, msg_tokens, estimate, budgets = D.tokens, D.msg_tokens, D.estimate, D.budgets
	local repair_tool_order = require("mare_lib.repair_tool_order")
	local budget = require("compact.budget")
	local SYSTEM = D.prompts.SYSTEM

	local function text_of(m)
		local parts = {}
		for _, b in ipairs(m.content or {}) do
			if type(b) == "table" and type(b.text) == "string" then
				if b.type == "text" or (type(b.type) == "string" and b.type:find(".", 1, true) ~= nil) then
					parts[#parts + 1] = b.text
				end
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
		return S.svc.session and S.svc.session:entry_id(D.original(m)) or nil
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

	-- Acknowledgement-only replies that models sometimes emit instead of a summary.
	local ACK_ONLY = {
		ack = true,
		acknowledged = true,
		ok = true,
		okay = true,
		done = true,
		understood = true,
		["got it"] = true,
		sure = true,
		yes = true,
		yep = true,
		yeah = true,
		noted = true,
		confirmed = true,
		ready = true,
		copy = true,
		["copy that"] = true,
		roger = true,
		["roger that"] = true,
		["will do"] = true,
		["sounds good"] = true,
		["all set"] = true,
		["no problem"] = true,
		thanks = true,
		["thank you"] = true,
		compacted = true,
		["summary complete"] = true,
		["compaction complete"] = true,
		["i understand"] = true,
		["i'll do that"] = true,
		["i will do that"] = true,
		good = true,
		fine = true,
		alright = true,
		["all right"] = true,
		right = true,
		great = true,
		perfect = true,
		cool = true,
		["n/a"] = true,
		none = true,
		["好的"] = true,
		["收到"] = true,
		["明白"] = true,
		["知道了"] = true,
		["了解"] = true,
		["完成"] = true,
		["没问题"] = true,
		["确认"] = true,
		["明白了"] = true,
		["知道了"] = true,
		["好"] = true,
		["行"] = true,
	}

	local META_STUB = {
		["summary follows"] = true,
		["the summary follows"] = true,
		["summary below"] = true,
		["summary to follow"] = true,
		["here is the summary"] = true,
		["here's the summary"] = true,
		["here is a summary"] = true,
		["here's a summary"] = true,
		["below is the summary"] = true,
		["the summary is below"] = true,
		["sure here is the summary"] = true,
		["certainly here is the summary"] = true,
		["i will summarize"] = true,
		["i'll summarize"] = true,
		["summarizing"] = true,
		["summary pending"] = true,
		["to be summarized"] = true,
		["nothing to summarize"] = true,
		["no summary"] = true,
		["以下是摘要"] = true,
		["以下为摘要"] = true,
		["摘要如下"] = true,
		["总结如下"] = true,
		["以下是总结"] = true,
	}

	local UNICODE_CLAUSE_SEPS = { "。", "，", "！", "？", "；", "：", "、", "…" }
	local UNICODE_TRIM_PUNCT = {
		"“",
		"”",
		"‘",
		"’",
		"（",
		"）",
		"【",
		"】",
		"「",
		"」",
		"『",
		"』",
		"《",
		"》",
		"—",
		"–",
	}

	local function normalize_unicode_punct(s)
		for _, sep in ipairs(UNICODE_CLAUSE_SEPS) do
			s = s:gsub(sep, ",")
		end
		for _, p in ipairs(UNICODE_TRIM_PUNCT) do
			s = s:gsub(p, " ")
		end
		return s
	end

	local function normalize_ack_clause(s)
		s = normalize_unicode_punct(s)
		s = s:gsub("^[%s%p]+", ""):gsub("[%s%p]+$", "")
		s = s:gsub("[%s]+", " ")
		return s:lower()
	end

	local function strip_body_prefix(line)
		local s = line:match("^%s*(.-)%s*$")
		-- Strip markdown bullet/numbered list and task checkbox prefixes.
		s = s:gsub("^[-*+]%s+", "")
		s = s:gsub("^%d+[.)]%s+", "")
		s = s:gsub("^%[[xX%s]%]%s+", "")
		return s:match("^%s*(.-)%s*$")
	end

	local function is_ack_or_stub_clause(norm)
		if ACK_ONLY[norm] or META_STUB[norm] then
			return true
		end
		-- Strip optional qualifier adjectives while keeping the lead-in phrase so
		-- "Here is the structured summary" -> "here is the summary" and
		-- "Concise summary follows" -> "summary follows", without matching bare "summary".
		local stripped = norm
		for _, word in ipairs({
			"sure",
			"certainly",
			"updated",
			"structured",
			"concise",
			"context",
			"brief",
			"short",
			"requested",
			"conversation",
		}) do
			stripped = stripped:gsub("%f[%w]" .. word .. "%f[%W]", "")
		end
		stripped = stripped:gsub("[%s]+", " "):match("^%s*(.-)%s*$") or ""
		return META_STUB[stripped] == true
	end

	local function is_ack_only_line(line)
		local stripped = strip_body_prefix(line)
		if stripped == "" then
			return true
		end
		-- Literal template placeholders like "[Completed tasks/changes]" are not substantive.
		if stripped:match("^%[[^%]]+%]$") then
			return true
		end
		local norm = normalize_ack_clause(stripped)
		if norm == "" then
			return true
		end
		if is_ack_or_stub_clause(norm) then
			return true
		end
		-- Handle chained short acknowledgements/lead-ins like "OK, understood." or "好的，收到！"
		local ascii_split = normalize_unicode_punct(stripped)
		local clauses, matched = 0, 0
		for part in ascii_split:gmatch("[^,!.;:]+") do
			local c = normalize_ack_clause(part)
			if c ~= "" then
				clauses = clauses + 1
				if is_ack_or_stub_clause(c) then
					matched = matched + 1
				end
			end
		end
		return clauses > 0 and clauses == matched
	end

	--- Validate that a summary response contains substantive body content (not empty,
	--- headings-only, acknowledgement-only, or bare meta lead-ins such as "ACK\nOK",
	--- "## Goal\n好的。", or "## Goal\nSummary follows") against the selected summary prompt.
	local function validate_summary(text, instruction)
		if type(text) ~= "string" or not text:find("%S") then
			return false, "summary came back empty"
		end
		local trimmed = text:match("^%s*(.-)%s*$")
		if not trimmed:find("[%w\128-\255]") then
			return false, "summary contained no substantive content"
		end
		local prompt_headings = {}
		local prompt_heading_count = 0
		if type(instruction) == "string" then
			for h in ("\n" .. instruction):gmatch("\n##+%s+([^\r\n]+)") do
				local key = h:match("^%s*(.-)%s*$"):lower()
				if key ~= "" and not prompt_headings[key] then
					prompt_headings[key] = true
					prompt_heading_count = prompt_heading_count + 1
				end
			end
		end
		local has_heading = false
		local matched_prompt_headings = 0
		local body_lines = {}
		for line in trimmed:gmatch("[^\r\n]+") do
			local heading_text = line:match("^%s*#+%s+(%S.-)%s*$")
			if heading_text or line:match("^%s*#+%s*$") then
				has_heading = true
				if heading_text and prompt_headings[heading_text:lower()] then
					matched_prompt_headings = matched_prompt_headings + 1
				end
			elseif line:find("[%w\128-\255]") then
				body_lines[#body_lines + 1] = line
			end
		end
		if #body_lines == 0 then
			return false,
				has_heading and "summary contained headings with no substantive body"
					or "summary contained no substantive content"
		end
		local substantive_lines = {}
		for _, line in ipairs(body_lines) do
			if not is_ack_only_line(line) then
				substantive_lines[#substantive_lines + 1] = line
			end
		end
		if #substantive_lines == 0 then
			return false, "summary was an acknowledgement instead of a substantive summary"
		end
		local expects_sections = prompt_heading_count > 0
		if expects_sections and (not has_heading or matched_prompt_headings > 0) and #substantive_lines == 1 then
			local single = strip_body_prefix(substantive_lines[1])
			local clean = normalize_ack_clause(single)
			local _, words = clean:gsub("%S+", "")
			local chars = utf8.len(clean) or #clean
			if words <= 1 and chars < 8 then
				return false, "summary was too short to satisfy the structured summary prompt"
			end
		end
		return true
	end

	local function is_provider_refusal(res)
		if res.stop_reason == "filtered" then
			return true
		end
		local function native_has_refusal(native)
			if type(native) ~= "table" then
				return false
			end
			for _, meta in pairs(native) do
				if type(meta) == "table" and meta.refusal == true then
					return true
				end
			end
			return false
		end
		if native_has_refusal(res.native) then
			return true
		end
		for _, b in ipairs(res.content or {}) do
			if type(b) == "table" and native_has_refusal(b.native) then
				return true
			end
		end
		return false
	end

	--- one summary request; checks the result (empty / truncated / degenerate / longer than its input)
	local function request(req, input_tokens, instruction)
		req.model = req.model or summary_model()
		req.purpose = "compact" -- llm/usage: counted apart from the conversation
		req.cancel = S.token
		req.cache = "read" -- reuse the prompt cache, don't write it
		req.session_id = S.svc.session and S.svc.session:info().session_id or nil
		local res = ctx.llm:complete(req)
		if res.stop_reason == "aborted" then
			return nil, "compaction cancelled", "cancelled"
		end
		if res.stop_reason == "error" then
			local kind = res.error_kind
			if kind == "retry_delay_too_long" and res.original_error_kind then
				kind = res.original_error_kind
			end
			local img_unsupported = type(res.error_data) == "table" and res.error_data.image_unsupported == true
			return nil, res.error or "summarization failed", kind, res.fallback_worthy, img_unsupported
		end
		if res.stop_reason == "length" then
			return nil,
				"summary hit the token cap and is incomplete — raise compact.summary_max_tokens, choose a summary_model with a larger output limit, or run /compact with a narrower focus",
				"length"
		end
		-- a filtered or provider-refused answer is a refusal, whatever text came with it: never a summary
		if is_provider_refusal(res) then
			return nil, "the summary was filtered by the provider", "policy"
		end
		for _, b in ipairs(res.content or {}) do
			if b.type == "tool_call" and not b.hosted then
				return nil, "the summarizer called a tool", "tool_call"
			end
		end
		if res.stop_reason ~= "stop" then
			return nil,
				("summary did not complete cleanly (%s)"):format(tostring(res.stop_reason or "unknown")),
				res.stop_reason
		end
		local text = ctx.llm:text_of(res)
		local valid, verr = validate_summary(text, instruction)
		if not valid then
			return nil, verr, "invalid_summary"
		end
		if input_tokens and tokens(text) > input_tokens then
			return nil, "summary is longer than what it summarizes", "nonshrinking"
		end
		return text
	end

	--- protocol units: an assistant message with tool calls and the results of those calls form
	--- one unit — dropped together, never apart
	---@param msgs table[]
	local function units_of(msgs)
		msgs = repair_tool_order(msgs)
		local units, i = {}, 1
		while i <= #msgs do
			local m = msgs[i]
			local u, j = { m }, i + 1
			if m.role == "assistant" then
				local ids = {}
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" and not b.hosted and b.id then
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
						if b.type == "tool_call" and not b.hosted and b.id then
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
					if b.type == "tool_call" and not b.hosted then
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

	-- A summary request that doesn't fit first budgets each tool result's combined text (in the
	-- request copy only) to this many characters including the truncation marker, then drops oldest
	-- units. Failed tool results keep both head and tail within the same budget so final
	-- build/test diagnostics survive.
	local SUMMARY_TOOL_RESULT_CHARS = 2000
	local SUMMARY_ERROR_HEAD_CHARS = 800
	local SUMMARY_ERROR_TAIL_CHARS = 1200
	local function format_trimmed_result_text(joined, total_len, is_error)
		local function marker_for(omitted)
			if is_error then
				return ("\n\n[... %d characters omitted ...]\n\n"):format(omitted)
			end
			return ("\n\n[... %d more characters truncated]"):format(omitted)
		end
		local function split_budget(keep)
			if is_error then
				local head_n = math.floor(keep * SUMMARY_ERROR_HEAD_CHARS / SUMMARY_TOOL_RESULT_CHARS)
				return head_n, keep - head_n
			end
			return keep, 0
		end
		-- Solve head + marker + tail <= SUMMARY_TOOL_RESULT_CHARS so marker overhead never makes a
		-- just-over-budget result longer.
		local head_n, tail_n = split_budget(SUMMARY_TOOL_RESULT_CHARS - cp_len(marker_for(total_len)))
		local marker = ""
		for _ = 1, 3 do
			local omitted = total_len - head_n - tail_n
			if omitted <= 0 or head_n + tail_n <= 0 then
				return nil
			end
			marker = marker_for(omitted)
			local max_keep = SUMMARY_TOOL_RESULT_CHARS - cp_len(marker)
			if max_keep <= 0 then
				return nil
			end
			if head_n + tail_n <= max_keep then
				break
			end
			head_n, tail_n = split_budget(max_keep)
		end
		local omitted = total_len - head_n - tail_n
		if omitted <= 0 or head_n + tail_n <= 0 then
			return nil
		end
		marker = marker_for(omitted)
		local trimmed = cp_head(joined, head_n) .. marker .. (tail_n > 0 and cp_tail(joined, tail_n) or "")
		if cp_len(trimmed) >= total_len then
			return nil
		end
		return trimmed
	end

	local function trim_result(m)
		if m.role ~= "tool_result" then
			return m
		end
		local text_parts, first_text_idx = {}, nil
		for i, b in ipairs(m.content or {}) do
			if type(b) == "table" and b.type == "text" then
				if not first_text_idx then
					first_text_idx = i
				end
				text_parts[#text_parts + 1] = b.text or ""
			end
		end
		if #text_parts == 0 then
			return m
		end
		local joined = #text_parts == 1 and text_parts[1] or table.concat(text_parts, "\n")
		local total_len = cp_len(joined)
		if total_len <= SUMMARY_TOOL_RESULT_CHARS then
			return m
		end
		local trimmed = format_trimmed_result_text(joined, total_len, m.is_error == true)
		if not trimmed then
			return m
		end
		local content = {}
		local placed = false
		for i, b in ipairs(m.content or {}) do
			if type(b) == "table" and b.type == "text" then
				if i == first_text_idx and not placed then
					content[#content + 1] = { type = "text", text = trimmed }
					placed = true
				end
			else
				content[#content + 1] = b
			end
		end
		local c = table.copy(m)
		c.content = content
		if msg_tokens(c) >= msg_tokens(m) then
			return m
		end
		return c
	end

	local FALLBACK_KINDS = {
		context_overflow = true,
		too_large = true,
		payload_too_large = true,
		rate_limit = true,
		quota = true,
		usage_limit = true,
		invalid_summary = true,
	}

	local function strip_images(m)
		local content, changed = {}, false
		for i, b in ipairs(m.content or {}) do
			if type(b) == "table" and b.type == "image" then
				content[i] = { type = "text", text = "[image omitted during compaction]" }
				changed = true
			else
				content[i] = b
			end
		end
		if not changed then
			return m
		end
		local c = table.copy(m)
		c.content = content
		return c
	end

	local function has_images_in_messages(msgs)
		for _, m in ipairs(msgs or {}) do
			for _, b in ipairs(m.content or {}) do
				if type(b) == "table" and b.type == "image" then
					return true
				end
			end
		end
		return false
	end

	local function has_images_in_units(units)
		for _, u in ipairs(units) do
			if has_images_in_messages(u) then
				return true
			end
		end
		return false
	end

	local LIVE_SHRINK_STEPS = { 0.85, 0.70, 0.50, 0.35 }

	local function request_context(model)
		if S.prepared and model and S.prepared.model and model.ref == S.prepared.model.ref then
			return S.prepared.system or "", S.prepared.tools or {}
		end
		local system = S.svc.context and S.svc.context:system_prompt(model) or SYSTEM
		local tools = S.svc.tools and S.svc.tools:definitions(model) or {}
		return system, tools
	end

	local function fingerprint_prepared_request(req, model, input_budget)
		local ok, digest = pcall(function()
			return mare.crypto.sha256(mare.json.encode({
				model = model and model.ref or nil,
				system = req.system,
				tools = req.tools,
				tool_choice = req.tool_choice,
				max_tokens = req.max_tokens,
				input_budget = input_budget,
				messages = req.messages,
			}))
		end)
		return ok and digest or nil
	end

	local function build_summary_request(
		model,
		prefix,
		units,
		instr,
		system,
		tools,
		out_cap,
		input_budget,
		opts,
		allow_fallback,
		trimmed,
		images_stripped
	)
		local msgs = {}
		for _, m in ipairs(prefix) do
			msgs[#msgs + 1] = images_stripped and strip_images(m) or m
		end
		for _, m in ipairs(flatten(units)) do
			local msg_out = m
			if trimmed then
				msg_out = trim_result(msg_out)
			end
			if images_stripped then
				msg_out = strip_images(msg_out)
			end
			msgs[#msgs + 1] = msg_out
		end
		local missing = missing_result(msgs)
		if missing then
			return nil, "summary request has a tool call without a result: " .. tostring(missing), "invalid_history"
		end
		msgs[#msgs + 1] = instr
		local extra = tokens(system or "") + (#tools > 0 and tokens(tools) or 0)
		local need = estimate(msgs) + extra
		if need > input_budget then
			return nil, "the summary request is longer than the window", "context_overflow", need, true
		end
		local input_limit = not (opts and opts.allow_expansion) and (need - extra) or nil
		local req = {
			model = model,
			system = system,
			tools = tools,
			tool_choice = "none",
			max_tokens = out_cap,
			no_fallback = allow_fallback or nil,
			messages = msgs,
		}
		return req, input_limit, need
	end

	local function too_large_message(units, need, input_budget)
		local last = units[1]
		local last_m = last and last[1]
		if not last_m then
			return ("the summary request is %d tokens; the summary model's window allows %d — nothing replaced"):format(
				need or 0,
				input_budget
			)
		end
		local t = msg_tokens(trim_result(last_m)) or need
		return ("message %s is %d tokens; the summary model's window allows %d — nothing replaced"):format(
			id_of(last_m) or ("(" .. (last_m.role or "unit") .. ")"),
			t,
			input_budget
		)
	end

	local function drop_prefix_units(units, count, dropped)
		if count <= 0 then
			return
		end
		local n = #units
		local take = math.min(count, n)
		if dropped then
			for i = 1, take do
				dropped[#dropped + 1] = units[i]
			end
		end
		for i = 1, n - take do
			units[i] = units[i + take]
		end
		for i = n - take + 1, n do
			units[i] = nil
		end
	end

	local function resolve_preflight_request(
		model,
		prefix,
		units,
		instr,
		system,
		tools,
		out_cap,
		input_budget,
		opts,
		allow_fallback,
		trimmed,
		images_stripped,
		dropped
	)
		local n_units = #units
		if n_units == 0 then
			local req, limit_or_err, need_or_kind, _, is_preflight = build_summary_request(
				model,
				prefix,
				units,
				instr,
				system,
				tools,
				out_cap,
				input_budget,
				opts,
				allow_fallback,
				trimmed,
				images_stripped
			)
			if req then
				return req, limit_or_err, need_or_kind, trimmed
			end
			if not is_preflight then
				return nil, limit_or_err, need_or_kind
			end
			if allow_fallback and FALLBACK_KINDS[need_or_kind] then
				return nil, limit_or_err, need_or_kind, true
			end
			return nil, limit_or_err, need_or_kind
		end

		local extra = tokens(system or "") + (#tools > 0 and tokens(tools) or 0)
		local instr_tokens = msg_tokens(instr)
		local prefix_msgs, prefix_tokens = {}, 0
		local active_calls, active_results = {}, {}
		local missing_call_ids, missing_id_count = 0, 0

		local function add_call(id)
			if type(id) ~= "string" or id == "" then
				missing_id_count = missing_id_count + 1
				return
			end
			local prev = active_calls[id] or 0
			active_calls[id] = prev + 1
			if prev == 0 and (active_results[id] or 0) == 0 then
				missing_call_ids = missing_call_ids + 1
			end
		end

		local function remove_call(id)
			if type(id) ~= "string" or id == "" then
				missing_id_count = missing_id_count - 1
				return
			end
			local prev = active_calls[id] or 0
			local next_c = prev - 1
			active_calls[id] = next_c
			if next_c == 0 and (active_results[id] or 0) == 0 then
				missing_call_ids = missing_call_ids - 1
			end
		end

		local function add_result(id)
			if not id then
				return
			end
			local prev = active_results[id] or 0
			active_results[id] = prev + 1
			if prev == 0 and (active_calls[id] or 0) > 0 then
				missing_call_ids = missing_call_ids - 1
			end
		end

		local function remove_result(id)
			if not id then
				return
			end
			local prev = active_results[id] or 0
			local next_r = prev - 1
			active_results[id] = next_r
			if next_r == 0 and (active_calls[id] or 0) > 0 then
				missing_call_ids = missing_call_ids + 1
			end
		end

		for _, m in ipairs(prefix) do
			local pm = images_stripped and strip_images(m) or m
			prefix_msgs[#prefix_msgs + 1] = pm
			prefix_tokens = prefix_tokens + msg_tokens(pm)
			if pm.role == "assistant" then
				for _, b in ipairs(pm.content or {}) do
					if b.type == "tool_call" and not b.hosted then
						add_call(b.id)
					end
				end
			elseif pm.role == "tool_result" and pm.tool_call_id then
				add_result(pm.tool_call_id)
			end
		end

		-- Single O(N) pass: prepare per-unit entries, token weights, and call->result expiration links.
		local unit_entries = {}
		local expire_results = {}
		local latest_call_unit = {}
		local active_tokens = 0

		for ui = 1, n_units do
			local u = units[ui]
			local non_result_tok = 0
			local call_ids = nil
			local result_entries = nil
			local stripped_map = nil
			for _, m in ipairs(u) do
				if m.role == "assistant" then
					local mb = images_stripped and strip_images(m) or m
					if mb ~= m then
						if not stripped_map then
							stripped_map = {}
						end
						stripped_map[m] = mb
					end
					local tok = msg_tokens(mb)
					non_result_tok = non_result_tok + tok
					for _, b in ipairs(mb.content or {}) do
						if b.type == "tool_call" and not b.hosted then
							add_call(b.id)
							if type(b.id) == "string" and b.id ~= "" then
								latest_call_unit[b.id] = ui
							end
							if not call_ids then
								call_ids = {}
							end
							call_ids[#call_ids + 1] = b.id
						end
					end
				elseif m.role == "tool_result" then
					local tid = m.tool_call_id or ""
					local owner_unit = latest_call_unit[tid]
					if owner_unit then
						local cur = m
						if trimmed then
							cur = trim_result(cur)
						end
						if images_stripped then
							cur = strip_images(cur)
						end
						local tok = msg_tokens(cur)
						active_tokens = active_tokens + tok
						add_result(m.tool_call_id)
						local entry = {
							unit = ui,
							raw = m,
							msg = cur,
							tok = tok,
							tid = m.tool_call_id,
						}
						local exp = expire_results[owner_unit]
						if not exp then
							exp = {}
							expire_results[owner_unit] = exp
						end
						exp[#exp + 1] = entry
						if not result_entries then
							result_entries = {}
						end
						result_entries[#result_entries + 1] = entry
					end
				else
					local mb = images_stripped and strip_images(m) or m
					if mb ~= m then
						if not stripped_map then
							stripped_map = {}
						end
						stripped_map[m] = mb
					end
					local tok = msg_tokens(mb)
					non_result_tok = non_result_tok + tok
				end
			end
			active_tokens = active_tokens + non_result_tok
			unit_entries[ui] = {
				non_result_tok = non_result_tok,
				call_ids = call_ids,
				result_entries = result_entries,
				stripped_map = stripped_map,
			}
		end

		local start = 1
		local function invalid_history_error()
			local msgs = {}
			for _, m in ipairs(prefix_msgs) do
				msgs[#msgs + 1] = m
			end
			local calls = {}
			for ui = start, n_units do
				for _, m in ipairs(units[ui]) do
					if m.role == "assistant" then
						local cur = images_stripped and strip_images(m) or m
						for _, b in ipairs(cur.content or {}) do
							if b.type == "tool_call" and not b.hosted and b.id then
								calls[b.id] = true
							end
						end
						msgs[#msgs + 1] = cur
					elseif m.role == "tool_result" then
						if calls[m.tool_call_id or ""] then
							local cur = m
							if trimmed then
								cur = trim_result(cur)
							end
							if images_stripped then
								cur = strip_images(cur)
							end
							msgs[#msgs + 1] = cur
						end
					else
						msgs[#msgs + 1] = images_stripped and strip_images(m) or m
					end
				end
			end
			local missing = missing_result(msgs)
			return "summary request has a tool call without a result: " .. tostring(missing)
		end

		local checked_trim = trimmed == true
		while true do
			if missing_id_count > 0 or missing_call_ids > 0 then
				local err = invalid_history_error()
				drop_prefix_units(units, start - 1, dropped)
				return nil, err, "invalid_history"
			end
			local need = prefix_tokens + active_tokens + instr_tokens + extra
			if need <= input_budget then
				local msgs = {}
				for _, m in ipairs(prefix_msgs) do
					msgs[#msgs + 1] = m
				end
				-- Build flattened messages directly using pre-trimmed/stripped result entries.
				local calls = {}
				for ui = start, n_units do
					local ue = unit_entries[ui]
					local res_map = nil
					if ue.result_entries then
						res_map = {}
						for _, re in ipairs(ue.result_entries) do
							res_map[re.raw] = re.msg
						end
					end
					local smap = ue.stripped_map
					for _, m in ipairs(units[ui]) do
						if m.role == "assistant" then
							local mb = (smap and smap[m]) or m
							for _, b in ipairs(mb.content or {}) do
								if b.type == "tool_call" and not b.hosted and b.id then
									calls[b.id] = true
								end
							end
							msgs[#msgs + 1] = mb
						elseif m.role == "tool_result" then
							if calls[m.tool_call_id or ""] then
								local cur = res_map and res_map[m]
								if not cur then
									cur = m
									if trimmed then
										cur = trim_result(cur)
									end
									if images_stripped then
										cur = strip_images(cur)
									end
								end
								msgs[#msgs + 1] = cur
							end
						else
							msgs[#msgs + 1] = (smap and smap[m]) or m
						end
					end
				end
				drop_prefix_units(units, start - 1, dropped)
				msgs[#msgs + 1] = instr
				local input_limit = not (opts and opts.allow_expansion) and (need - extra) or nil
				local req = {
					model = model,
					system = system,
					tools = tools,
					tool_choice = "none",
					max_tokens = out_cap,
					no_fallback = allow_fallback or nil,
					messages = msgs,
				}
				return req, input_limit, need, trimmed
			end

			if allow_fallback and FALLBACK_KINDS["context_overflow"] then
				drop_prefix_units(units, start - 1, dropped)
				return nil, "the summary request is longer than the window", "context_overflow", true
			end

			local trimmed_any = false
			if not checked_trim then
				checked_trim = true
				for ui = start, n_units do
					local res_list = unit_entries[ui].result_entries
					if res_list then
						for _, re in ipairs(res_list) do
							local tm = trim_result(re.raw)
							if tm ~= re.raw then
								if images_stripped then
									tm = strip_images(tm)
								end
								local ttok = msg_tokens(tm)
								active_tokens = active_tokens - re.tok + ttok
								re.msg = tm
								re.tok = ttok
								trimmed_any = true
							end
						end
					end
				end
			end

			if trimmed_any then
				trimmed = true
			elseif start < n_units then
				local ue = unit_entries[start]
				active_tokens = active_tokens - ue.non_result_tok
				if ue.call_ids then
					for _, cid in ipairs(ue.call_ids) do
						remove_call(cid)
					end
				end
				local exp = expire_results[start]
				if exp then
					for _, re in ipairs(exp) do
						active_tokens = active_tokens - re.tok
						remove_result(re.tid)
					end
				end
				start = start + 1
			else
				drop_prefix_units(units, start - 1, dropped)
				return nil, too_large_message(units, need, input_budget), "too_large"
			end
		end
	end

	local function summarize_with_model(model, prefix, units_in, instruction, allow_fallback, opts)
		local b, berr = budgets(model)
		if not b then
			return nil, berr, "context_overflow"
		end
		local units = {}
		for i, u in ipairs(units_in) do
			units[i] = u
		end
		local summary_b = budget.summary(cfg, model, b)
		local out_cap, input_budget = summary_b.out_cap, summary_b.input_budget
		local system, tools = request_context(model)
		local instr = { role = "user", content = { { type = "text", text = instruction } } }
		local dropped, without_tools, trimmed, images_stripped = {}, false, false, false
		local live_overflow_step, live_drop_count = 0, 0
		while true do
			local req, input_limit_or_err, need_or_kind, flag = resolve_preflight_request(
				model,
				prefix,
				units,
				instr,
				system,
				tools,
				out_cap,
				input_budget,
				opts,
				allow_fallback,
				trimmed,
				images_stripped,
				dropped
			)
			if not req then
				if flag == true then
					return nil, input_limit_or_err, need_or_kind, true
				end
				return nil, input_limit_or_err, need_or_kind
			end
			trimmed = flag == true
			if S.prepared then
				S.prepared.last_summary_attempt = {
					fingerprint = fingerprint_prepared_request(req, model, input_budget),
					model_ref = model.ref,
					used_fallback = opts and opts._used_fallback or false,
					primary_ref = opts and opts._primary_ref or model.ref,
					without_tools = without_tools,
					images_stripped = images_stripped,
					trimmed = trimmed,
					live_drop_count = live_drop_count,
				}
			end
			local s, err, kind, worthy, image_unsupported = request(req, input_limit_or_err, instruction)
			if s then
				return s, dropped
			end
			image_unsupported = kind == "image_limit" and image_unsupported == true
			local has_images = has_images_in_messages(prefix) or has_images_in_units(units)
			local media_overflow = (kind == "image_limit" or kind == "payload_too_large")
				and not images_stripped
				and has_images
			local is_overflow = kind == "context_overflow"
				or kind == "payload_too_large"
				or (kind == "image_limit" and not image_unsupported)
			if
				(kind == "tool_call" or (kind == "payload_too_large" and not media_overflow))
				and #tools > 0
				and not without_tools
			then
				tools, without_tools = {}, true
			elseif media_overflow and not images_stripped then
				images_stripped = true
			elseif allow_fallback and (FALLBACK_KINDS[kind] or worthy) then
				-- `no_fallback` held back `fallback_models`; the current model's attempt has them
				return nil, err, kind, true
			else
				local trimmable = false
				if is_overflow and not trimmed then
					for _, m in ipairs(flatten(units)) do
						trimmable = trimmable or trim_result(m) ~= m
					end
				end
				if trimmable then
					trimmed = true
				elseif is_overflow and #units > 1 and live_overflow_step < #LIVE_SHRINK_STEPS then
					live_overflow_step = live_overflow_step + 1
					local keep = math.max(1, math.floor(#units * LIVE_SHRINK_STEPS[live_overflow_step]))
					local drop_n = math.max(1, #units - keep)
					drop_prefix_units(units, drop_n, dropped)
					live_drop_count = live_drop_count + drop_n
				elseif is_overflow and #units == 1 then
					return nil, too_large_message(units, need_or_kind, input_budget), "too_large"
				else
					return nil, err, kind
				end
			end
		end
	end

	--- Summarize `units`: the request replays
	--- the current system prompt, tool declarations and the protected prefix (earlier summary,
	--- preserved user messages) followed by the units, with the instruction as the last user
	--- message; tool_choice = none (once more without tools if the model still calls one). Too
	--- long → cut every tool result to 2000 characters, then drop the oldest unit and retry
	--- `prefix` is never dropped. If a configured summary model
	--- fails due to window or limit/quota — or an error `fallback_models` answer (overloaded, missing
	--- model) — retry once with the current model, whose request may still use `fallback_models`:
	--- summary model → current model → fallback_models (never on policy refusal or cancellation;
	--- usage is recorded for every attempt). Returns summary, dropped
	--- (units) | nil, err, kind.
	local function summarize(prefix, units, instruction, opts)
		local current = ctx.llm:current()
		local primary = summary_model()
		local can_fallback = current ~= nil and primary ~= nil and primary.ref ~= current.ref
		local primary_opts = opts
		if opts or primary then
			primary_opts = table.copy(opts or {})
			primary_opts._used_fallback = false
			primary_opts._primary_ref = primary and primary.ref or nil
		end
		local s, dropped, kind, handoff =
			summarize_with_model(primary, prefix, units, instruction, can_fallback, primary_opts)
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
			local fallback_opts = table.copy(opts or {})
			fallback_opts._used_fallback = true
			fallback_opts._primary_ref = primary.ref
			local s2, dropped2, kind2 = summarize_with_model(current, prefix, units, instruction, false, fallback_opts)
			if s2 then
				return s2, dropped2
			end
			dropped, kind = dropped2, kind2
		end
		local alt =
			ctx.bus:waterfall("compact/summary-error", { error = dropped, kind = kind, messages = flatten(units) })
		if type(alt) == "table" and validate_summary(alt.summary, instruction) then
			return alt.summary, {}
		end
		return nil, dropped, kind
	end

	local function resolve_probe_model(choices)
		local current = ctx.llm:current()
		local primary = summary_model()
		if choices and choices.used_fallback then
			if not primary or primary.ref ~= choices.primary_ref or not current or primary.ref == current.ref then
				return nil
			end
			return current
		end
		return primary
	end

	local function fingerprint_probe_leg(prefix, units_in, instruction, opts, choices)
		local model = resolve_probe_model(choices)
		if not model then
			return nil
		end
		local b = budgets(model)
		if not b then
			return nil
		end
		local summary_b = budget.summary(cfg, model, b)
		local out_cap, input_budget = summary_b.out_cap, summary_b.input_budget
		local system, tools = request_context(model)
		local instr = { role = "user", content = { { type = "text", text = instruction } } }
		local units = {}
		for i, u in ipairs(units_in) do
			units[i] = u
		end
		local req, _, _, trimmed = resolve_preflight_request(
			model,
			prefix,
			units,
			instr,
			system,
			tools,
			out_cap,
			input_budget,
			opts,
			false,
			false,
			false,
			nil
		)
		if not req then
			return nil
		end
		if choices then
			local images_stripped = choices.images_stripped == true
			if choices.trimmed then
				trimmed = true
			end
			if choices.without_tools then
				tools = {}
			end
			if choices.live_drop_count and choices.live_drop_count > 0 then
				if #units <= choices.live_drop_count then
					return nil
				end
				drop_prefix_units(units, choices.live_drop_count, nil)
			end
			req = build_summary_request(
				model,
				prefix,
				units,
				instr,
				system,
				tools,
				out_cap,
				input_budget,
				opts,
				false,
				trimmed,
				images_stripped
			)
			if not req then
				return nil
			end
		end
		return fingerprint_prepared_request(req, model, input_budget)
	end

	local function fits_budget(model, prefix, units_in, instruction)
		if not model then
			return false
		end
		local b = budgets(model)
		if not b then
			return false
		end
		local summary_b = budget.summary(cfg, model, b)
		local system, tools = request_context(model)
		local instr = { role = "user", content = { { type = "text", text = instruction } } }
		local req = build_summary_request(
			model,
			prefix,
			units_in,
			instr,
			system,
			tools,
			summary_b.out_cap,
			summary_b.input_budget,
			nil,
			false,
			false,
			false
		)
		return req ~= nil
	end

	return {
		text_of = text_of,
		cp_len = cp_len,
		cp_head = cp_head,
		cp_tail = cp_tail,
		id_of = id_of,
		session_path = session_path,
		summary_model = summary_model,
		fits_budget = fits_budget,
		fingerprint_probe_leg = fingerprint_probe_leg,
		repair_tool_order = repair_tool_order,
		units_of = units_of,
		summarize = summarize,
	}
end
