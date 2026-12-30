-- mare_lib.internal.text: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Text and markup: BOM/trim, token counts, tool-result text, inline-code stripping, data blocks
-- with closing-tag escaping, UTF-8 truncation, text/label sanitizing and bounded notices. Called
-- once per mare_lib load with its table `M`; installs these fields there.
return function(M)
	local UTF8_BOM = "\239\187\191"

	--- Strip at most one leading UTF-8 BOM (`EF BB BF`) from file text before parsing JSON.
	function M.strip_utf8_bom(text)
		if type(text) == "string" and text:sub(1, 3) == UTF8_BOM then
			return text:sub(4)
		end
		return text
	end

	function M.trim(text)
		return M.trim_end(M.trim_start(text))
	end

	function M.trim_start(text)
		return (text:gsub("^%s+", ""))
	end

	function M.trim_end(text)
		local i = #text
		while i >= 1 do
			local b = string.byte(text, i)
			if b == 32 or (b >= 9 and b <= 13) then
				i = i - 1
			else
				break
			end
		end
		return i == #text and text or string.sub(text, 1, i)
	end

	local non_whitespace_re
	--- Whether `text` is a string containing at least one non-whitespace Unicode character.
	function M.has_non_whitespace(text)
		if type(text) ~= "string" or text == "" then
			return false
		end
		if non_whitespace_re == nil then
			non_whitespace_re = (mare and mare.text and mare.text.regex and mare.text.regex("\\S")) or false
		end
		if non_whitespace_re then
			local ok, matched = pcall(non_whitespace_re.is_match, non_whitespace_re, text)
			if ok then
				return matched
			end
		end
		return text:match("%S") ~= nil
	end

	function M.format_token_count(n)
		if n >= 1e6 then
			return ("%.1fM"):format(n / 1e6)
		end
		return n >= 1000 and ("%.1fk"):format(n / 1000) or tostring(n)
	end

	--- Convert a tool result's string or text blocks to display text.
	function M.tool_result_text(result)
		if type(result.content) == "string" then
			return result.content
		end
		local parts = {}
		for _, block in ipairs(result.content or {}) do
			if block.type == "text" then
				parts[#parts + 1] = block.text
			end
		end
		return table.concat(parts, "\n")
	end

	--- Strip Markdown fenced and inline code spans before applying a text cleanup function.
	---@param text string
	---@param strip_unquoted fun(segment: string): string
	---@return string
	function M.strip_markdown_code_spans(text, strip_unquoted)
		if type(text) ~= "string" or text == "" then
			return text
		end
		local out, cursor, n = {}, 1, #text
		while cursor <= n do
			local f_bt = text:find("```", cursor, true)
			local f_ti = text:find("~~~", cursor, true)
			local f_in = text:find("`", cursor, true)
			local q_start, q_end
			if f_bt and (not f_ti or f_bt <= f_ti) and (not f_in or f_bt <= f_in) then
				q_start = f_bt
				local close = text:find("```", f_bt + 3, true)
				q_end = close and (close + 2) or n
			elseif f_ti and (not f_in or f_ti <= f_in) then
				q_start = f_ti
				local close = text:find("~~~", f_ti + 3, true)
				q_end = close and (close + 2) or n
			elseif f_in then
				local nl = text:find("\n", f_in + 1, true)
				local close = text:find("`", f_in + 1, true)
				if close and (not nl or close < nl) then
					q_start, q_end = f_in, close
				else
					out[#out + 1] = strip_unquoted(text:sub(cursor, f_in))
					cursor = f_in + 1
					goto continue_loop
				end
			end
			if not q_start then
				out[#out + 1] = strip_unquoted(text:sub(cursor))
				break
			end
			if q_start > cursor then
				out[#out + 1] = strip_unquoted(text:sub(cursor, q_start - 1))
			end
			out[#out + 1] = text:sub(q_start, q_end)
			cursor = q_end + 1
			::continue_loop::
		end
		return table.concat(out)
	end

	--- Re-project a canonical queue `inbox` table and keep `image_markers` offsets aligned.
	local ATTR_ESCAPES = {
		["&"] = "&amp;",
		["<"] = "&lt;",
		[">"] = "&gt;",
		['"'] = "&quot;",
		["'"] = "&apos;",
		["\n"] = "&#10;",
		["\r"] = "&#13;",
		["\t"] = "&#9;",
	}

	local function validate_block_tag(tag)
		assert(type(tag) == "string" and tag:match("^[%a_][%w_%-%.]*$"), "invalid data block tag")
		return tag
	end

	local function normalize_block_tags(tags)
		local list = {}
		if type(tags) == "string" then
			list[1] = validate_block_tag(tags)
		elseif type(tags) == "table" then
			for _, tag in ipairs(tags) do
				list[#list + 1] = validate_block_tag(tag)
			end
		elseif tags ~= nil then
			error("invalid data block tags")
		end
		return list
	end

	local function collect_closing_tag_escapes(text, tag_list)
		local lower = string.lower(text)
		local escape_end = {}
		for _, tag in ipairs(tag_list) do
			local pattern = "<%s*/%s*" .. string.lower(tag):gsub("%p", "%%%0")
			local pos = 1
			while true do
				local s, e = string.find(lower, pattern, pos)
				if not s then
					break
				end
				if not escape_end[s] or e > escape_end[s] then
					escape_end[s] = e
				end
				pos = e + 1
			end
		end
		local starts = {}
		for s in pairs(escape_end) do
			starts[#starts + 1] = s
		end
		table.sort(starts)
		return starts, escape_end
	end

	local function utf8_char_len(s, i)
		local b = string.byte(s, i)
		if not b then
			return 0
		end
		if b < 0x80 then
			return 1
		elseif b >= 0xC2 and b <= 0xDF then
			local b2 = string.byte(s, i + 1)
			if b2 and b2 >= 0x80 and b2 <= 0xBF then
				return 2
			end
		elseif b >= 0xE0 and b <= 0xEF then
			local b2, b3 = string.byte(s, i + 1), string.byte(s, i + 2)
			if b2 and b3 and b2 >= 0x80 and b2 <= 0xBF and b3 >= 0x80 and b3 <= 0xBF then
				return 3
			end
		elseif b >= 0xF0 and b <= 0xF4 then
			local b2, b3, b4 = string.byte(s, i + 1), string.byte(s, i + 2), string.byte(s, i + 3)
			if
				b2
				and b3
				and b4
				and b2 >= 0x80
				and b2 <= 0xBF
				and b3 >= 0x80
				and b3 <= 0xBF
				and b4 >= 0x80
				and b4 <= 0xBF
			then
				return 4
			end
		end
		return 1
	end

	--- Escape closing forms (`</tag`, any case, optional whitespace) for `tags` (a single tag string
	--- or an array of tag strings) by replacing the leading `<` with `&lt;`.
	function M.escape_closing_tags(text, tags)
		local s = tostring(text or "")
		local tag_list = normalize_block_tags(tags)
		if #tag_list == 0 or s == "" then
			return s
		end
		local starts = collect_closing_tag_escapes(s, tag_list)
		if #starts == 0 then
			return s
		end
		local out, pos = {}, 1
		for _, idx in ipairs(starts) do
			out[#out + 1] = string.sub(s, pos, idx - 1) .. "&lt;"
			pos = idx + 1
		end
		out[#out + 1] = string.sub(s, pos)
		return table.concat(out)
	end

	local function escape_and_bound_body(text, tag_list, body_limit, suffix)
		local scan_text = text
		local safe_suffix, content_budget
		if body_limit ~= nil and #text > body_limit then
			safe_suffix = M.escape_closing_tags(suffix or "", tag_list)
			content_budget = body_limit - #safe_suffix
			if content_budget <= 0 then
				return nil
			end
			local max_tag_len = 0
			for _, tag in ipairs(tag_list) do
				if #tag > max_tag_len then
					max_tag_len = #tag
				end
			end
			-- Cap tag scanning to the budget window so huge inputs never collect/sort all tags.
			scan_text = string.sub(text, 1, content_budget + 64 + max_tag_len)
		end
		local starts, escape_end = collect_closing_tag_escapes(scan_text, tag_list)
		local escaped_len = #scan_text + #starts * 3
		if body_limit == nil or (#text <= body_limit and escaped_len <= body_limit) then
			if #starts == 0 then
				return text
			end
			local out, pos = {}, 1
			for _, idx in ipairs(starts) do
				out[#out + 1] = string.sub(text, pos, idx - 1) .. "&lt;"
				pos = idx + 1
			end
			out[#out + 1] = string.sub(text, pos)
			return table.concat(out)
		end
		safe_suffix = safe_suffix or M.escape_closing_tags(suffix or "", tag_list)
		content_budget = content_budget or (body_limit - #safe_suffix)
		if content_budget <= 0 then
			return nil
		end
		local out, used, i, n = {}, 0, 1, #scan_text
		while i <= n do
			local esc_e = escape_end[i]
			if esc_e then
				-- Keep the escaped closing-tag prefix atomic when bounded; always keep `&lt;` atomic.
				local unit_end = (esc_e - i <= 64) and esc_e or i
				local chunk = "&lt;" .. string.sub(scan_text, i + 1, unit_end)
				if used + #chunk > content_budget then
					break
				end
				out[#out + 1] = chunk
				used = used + #chunk
				i = unit_end + 1
			else
				local clen = utf8_char_len(scan_text, i)
				if used + clen > content_budget then
					break
				end
				out[#out + 1] = string.sub(scan_text, i, i + clen - 1)
				used = used + clen
				i = i + clen
			end
		end
		local prefix = M.trim_end(table.concat(out))
		if prefix == "" then
			return nil
		end
		return prefix .. safe_suffix
	end

	--- Wrap outside content in a data boundary block `<tag k="v">\nbody\n</tag>`. Attribute values
	--- are fully XML-escaped; in the body every closing form of `tag` (and any extra tags listed in
	--- `opts.escape_tags`, any case, whitespace allowed) is escaped so the content stays readable and
	--- cannot end the block (or an enclosing tag) early. When `opts.max_bytes` is set, the final
	--- rendered block is bounded to `<= opts.max_bytes` bytes (reserving space for
	--- `opts.truncate_suffix` when truncated and keeping UTF-8 characters and escape units intact);
	--- returns `nil` when `opts.max_bytes` cannot fit the block wrapper and any content.
	function M.data_block(tag, attrs, body, opts)
		validate_block_tag(tag)
		local keys = {}
		for key in pairs(attrs or {}) do
			assert(type(key) == "string" and key:match("^[%a_][%w_%-%.]*$"), "invalid data block attribute")
			keys[#keys + 1] = key
		end
		table.sort(keys)
		local open = { "<" .. tag }
		for _, key in ipairs(keys) do
			open[#open + 1] = ('%s="%s"'):format(
				key,
				(string.gsub(tostring(attrs[key]), "[&<>\"'\r\n\t]", ATTR_ESCAPES))
			)
		end
		local tag_list = { tag }
		if type(opts) == "table" and opts.escape_tags ~= nil then
			for _, extra in ipairs(normalize_block_tags(opts.escape_tags)) do
				tag_list[#tag_list + 1] = extra
			end
		end
		local text = string.gsub(tostring(body or ""), "\n$", "")
		local open_line = table.concat(open, " ") .. ">\n"
		local close_line = "\n</" .. tag .. ">"
		local body_limit = nil
		if type(opts) == "table" and opts.max_bytes ~= nil then
			body_limit = opts.max_bytes - #open_line - #close_line
			if body_limit <= 0 then
				return nil
			end
		end
		local rendered_body =
			escape_and_bound_body(text, tag_list, body_limit, type(opts) == "table" and opts.truncate_suffix or nil)
		if rendered_body == nil then
			return nil
		end
		return open_line .. rendered_body .. close_line
	end

	--- Truncate `s` on a UTF-8 boundary by lines/bytes (`max_lines`), code points (`max_chars`),
	--- or bytes (`max_bytes`). Returns `(text, truncated)`.
	--- - `max_lines`: delegates to `mare.text.truncate` (`keep = "middle"` by default) and appends
	---   the `[output truncated: showing...]` notice when truncated.
	--- - `max_chars`: caps to `max_chars` code points, reserving space for `suffix` when truncated
	---   or when `force_suffix` is true.
	--- - `max_bytes` (without `max_lines`): caps to `max_bytes` bytes via `mare.text.cut`; with
	---   `floor_one_char = true` and `max_bytes > 0`, advances at least one UTF-8 character so
	---   byte-offset pagination never stalls on a character wider than `max_bytes`.
	function M.truncate_utf8(s, opts)
		opts = opts or {}
		if opts.max_lines ~= nil then
			local out, info = mare.text.truncate(s, {
				max_lines = opts.max_lines,
				max_bytes = opts.max_bytes,
				keep = opts.keep or "middle",
				max_line_chars = opts.max_line_chars or 0,
			})
			if info.truncated then
				local h, t, n = info.head_lines or 0, info.tail_lines or 0, info.total_lines
				local which = t > 0 and h > 0 and ("lines 1-%d and %d-%d"):format(h, n - t + 1, n)
					or t > 0 and ("lines %d-%d"):format(n - t + 1, n)
					or ("lines 1-%d"):format(h)
				out = out .. ("\n[output truncated: showing %s of %d]"):format(which, n)
			end
			return out, info.truncated
		end
		if opts.max_chars ~= nil then
			local max_chars = opts.max_chars
			local suffix = opts.suffix
			local over = utf8.offset(s, max_chars + 1) ~= nil
			if suffix then
				if opts.force_suffix or over then
					local suffix_chars = utf8.len(suffix) or #suffix
					if over or utf8.offset(s .. suffix, max_chars + 1) ~= nil then
						return mare.text.cut(s, math.max(0, max_chars - suffix_chars), { unit = "chars" })
							.. mare.text.cut(suffix, max_chars, { unit = "chars" }),
							true
					end
					return s .. suffix, true
				end
				return s, false
			end
			if not over then
				return s, false
			end
			return mare.text.cut(s, max_chars, { unit = "chars" }), true
		end
		local max_bytes = opts.max_bytes
		if max_bytes == nil then
			return s, false
		end
		if #s <= max_bytes then
			return s, false
		end
		if max_bytes <= 0 then
			return "", #s > 0
		end
		local capped = mare.text.cut(s, max_bytes)
		if opts.floor_one_char and capped == "" then
			-- First character is wider than max_bytes: advance by one UTF-8 character so pagination never stalls.
			local cut = 1
			while cut < #s and (string.byte(s, cut + 1) or 0) >= 0x80 and (string.byte(s, cut + 1) or 0) < 0xc0 do
				cut = cut + 1
			end
			capped = s:sub(1, cut)
		end
		return capped, #capped < #s
	end

	--- Strip ANSI sequences, control bytes, and invisible Unicode format characters while
	--- preserving newlines.
	function M.sanitize_text(value)
		if value == nil then
			return ""
		end
		local s = mare.text.sanitize(tostring(value))
		return mare.text.strip_invisible(s)
	end

	--- Normalize untrusted external values into a single-line safe diagnostic label.
	function M.sanitize_label(value)
		return (M.sanitize_text(value):gsub("%s+", " "):match("^%s*(.-)%s*$"))
	end

	--- Retain `text` within `(max_bytes, max_lines)` with `suffix` appended, compacting
	--- `suffix` instead of raising when the budget cannot accommodate the full notice.
	function M.retain_with_notice(text, max_bytes, max_lines, suffix)
		local ok, retained = pcall(mare.text.retain, text, {
			max_bytes = max_bytes,
			max_lines = max_lines,
			suffix = suffix,
		})
		if ok then
			return retained
		end
		max_bytes = math.max(0, math.floor(tonumber(max_bytes) or 0))
		max_lines = math.max(0, math.floor(tonumber(max_lines) or 0))
		if max_bytes <= 0 or max_lines <= 0 then
			return ""
		end
		local notice = tostring(suffix or ""):gsub("^\n+", ""):gsub("\n+$", "")
		local lines = {}
		for line in (notice .. "\n"):gmatch("([^\n]*)\n") do
			if line ~= "" or #lines > 0 then
				lines[#lines + 1] = line
				if #lines >= max_lines then
					break
				end
			end
		end
		notice = table.concat(lines, "\n")
		if notice == "" then
			local out = mare.text.truncate(tostring(text or ""), {
				max_bytes = max_bytes,
				max_lines = max_lines,
				keep = "head",
			})
			-- `mare.text.truncate` appends `\n[… N lines omitted …]`, which can exceed `max_lines` when `max_lines == 1`.
			local kept = {}
			for line in (out .. "\n"):gmatch("([^\n]*)\n") do
				if #kept >= max_lines then
					break
				end
				kept[#kept + 1] = line
			end
			notice = table.concat(kept, "\n")
		end
		if #notice <= max_bytes then
			return notice
		end
		return mare.text.cut(notice, max_bytes)
	end

	--- Replace inline base64 data URLs with `[image omitted]`, leaving surrounding text intact.
	---@param text string
	---@return string
	function M.redact_data_urls(text)
		return (tostring(text or ""):gsub("data:[^;,%s]+;base64,[A-Za-z0-9+/=_-]+", "[image omitted]"))
	end
end
