-- compact.stages.fit: request copies of messages made smaller to fit a summary request: long tool
-- results trimmed, images left out. Loaded by compact.stages.summarize; part of the lazy
-- `compact.stages` module.
return function(cp_len, cp_head, cp_tail, msg_tokens)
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

	return {
		trim_result = trim_result,
		strip_images = strip_images,
		has_images_in_messages = has_images_in_messages,
		has_images_in_units = has_images_in_units,
	}
end
