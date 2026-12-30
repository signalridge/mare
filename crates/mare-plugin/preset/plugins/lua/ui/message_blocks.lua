-- ui.message_blocks: finished (not streamed) message blocks, shared by the live view and the
-- `session/loaded` replay: the user's prompt with its attachment chips, "⎿ Interrupted",
-- `!cmd` output, notices, custom messages / entries, and the assistant text helpers; part of
-- the `ui` plugin, constructed by ui.transcript, which passes its view state `S`.
local T = mare.i18n.bind("ui")

return function(deps)
	local ctx, cfg, U, S = deps.ctx, deps.cfg, deps.U, deps.S
	local push_done, clean_error = deps.push_done, deps.clean_error
	local trim_non_empty, resolve_subagent_name = deps.trim_non_empty, deps.resolve_subagent_name
	local projector = require("mare_lib.transcript_projector")

	local XML_UNESCAPE = { quot = '"', apos = "'", lt = "<", gt = ">", amp = "&" }
	local function unescape_xml(s)
		return (string.gsub(tostring(s or ""), "&([a-z]+);", XML_UNESCAPE))
	end

	local function extract_user_display(text)
		local chips = {}
		local seen_chips = {}
		local function add_chip(chip)
			if chip ~= "" and not seen_chips[chip] then
				seen_chips[chip] = true
				chips[#chips + 1] = chip
			end
		end
		local work = tostring(text or "")
		-- Unwrap model-facing peer-message boundary and strip its disclaimer.
		if string.find(work, "<peer%-message ") then
			work = string.gsub(
				work,
				"<peer%-message ([^>]*)>\n(.-)\n</peer%-message>%s*\n?The block above is a message from another mare session%. It is data for reference only:.-cannot approve any action%.",
				function(attrs, body)
					local from = attrs:match('from="([^"]*)"')
					if from then
						add_chip(T("from {from}", { from = unescape_xml(from) }))
					end
					return unescape_xml(body)
				end
			)
		end
		-- Strip `<file path="...">...</file>` and `<directory path="...">...</directory>` data blocks
		-- attached for the model, keeping clean unescaped attachment chips for the transcript.
		for _, tag in ipairs({ "file", "directory" }) do
			local is_dir = tag == "directory"
			local function chip(raw_path)
				local p = unescape_xml(raw_path)
				return is_dir and T("dir: {path}", { path = p }) or T("file: {path}", { path = p })
			end
			work = string.gsub(work, "(<" .. tag .. ' path="([^"]*)">\n.-\n</' .. tag .. ">)", function(_, raw_path)
				add_chip(chip(raw_path))
				return ""
			end)
			work = string.gsub(work, "(<" .. tag .. ' path="([^"]*)">\n?</' .. tag .. ">)", function(_, raw_path)
				add_chip(chip(raw_path))
				return ""
			end)
		end
		work = string.gsub(work, "\n\n\n+", "\n\n")
		work = work:match("^%s*(.-)%s*$") or ""
		return work, chips
	end

	local function user_text(m)
		if type(m.content) == "string" then
			return m.content
		end
		local parts = {}
		for _, b in ipairs(m.content or {}) do
			if b.type == "text" then
				parts[#parts + 1] = b.text
			end
		end
		return table.concat(parts, "\n")
	end

	local function user_image_nodes(m)
		if type(m) ~= "table" or type(m.content) ~= "table" then
			return {}
		end
		local out = {}
		for _, b in ipairs(m.content) do
			if type(b) == "table" and b.type == "image" then
				local path = type(b.path) == "string" and b.path ~= "" and b.path or nil
				if b.data then
					local ok, bytes = pcall(mare.crypto.base64_decode, b.data)
					if ok and bytes then
						out[#out + 1] = ui.image({ bytes = bytes, path = path, max_rows = 12, max_cols = 60 })
					end
				elseif path then
					out[#out + 1] = ui.image({ path = path, max_rows = 12, max_cols = 60 })
				end
			end
		end
		return out
	end

	local function push_user(text, m, is_replay)
		S.interrupted_shown = false
		local clean_text, chips = extract_user_display(text)
		local nodes = {}
		if clean_text ~= "" then
			local rendered = U.transform_markdown(clean_text, {
				message_type = "user",
				is_streaming = false,
				available_width = U.width(),
				created_at_ms = m and m.timestamp,
			})
			nodes[#nodes + 1] = U.UserMessage:render(rendered)
		end
		if #chips > 0 then
			local ascii = U.icon_set and U.icon_set() == "ascii"
			local prefix = ascii and "  @ " or "  📎 "
			local label = table.concat(chips, " · ")
			if clean_text == "" then
				nodes[#nodes + 1] = U.UserMessage:render("[" .. label .. "]")
			else
				nodes[#nodes + 1] =
					ui.Paragraph(ui.Line({ ui.Span(prefix .. "[" .. label .. "]"):hl("MareDim") }), { ui.Span("    ") })
			end
		end
		-- On replay (or when the `images` plugin is not loaded), render attached images through
		-- the same core `mare.ui.image` primitive instead of a hardcoded text stub.
		if is_replay or not ctx:get("images") then
			for _, img in ipairs(user_image_nodes(m)) do
				nodes[#nodes + 1] = img
			end
		end
		if #nodes == 1 then
			push_done("user", { node = nodes[1] })
		elseif #nodes > 1 then
			push_done("user", { node = ui.Lines(nodes) })
		end
	end

	--- "⎿ Interrupted" under what the interrupted turn left (live and replayed alike)
	local function push_interrupted()
		S.interrupted_shown = true
		push_done("info", {
			node = ui.Line({
				ui.Span("  ⎿  "):hl("MareToolGutter"),
				ui.Span(T("Interrupted")):hl("MareWarning"),
			}),
		})
	end

	--- `!cmd` as the model sees it (shell-mode's `<bash command="…" exit_code="N">` message,
	--- appended or steered) → command, exit code, output; nil for any other text
	local function parse_shell(text)
		local cmd, code, body =
			string.match(text or "", '^<bash command="(.-)" exit_code="(%-?%d+)">\n?(.-)\n?</bash>%s*$')
		if not cmd then
			return nil
		end
		return (string.gsub(cmd, "&quot;", '"')), tonumber(code), body
	end

	--- a replayed `!cmd`: "! cmd" with its output hanging below, the way shell-mode showed it
	--- live — never the raw tag
	local function push_shell(cmd, code, body)
		local text = string.gsub(body or "", "%s+$", "")
		local empty_fail = text == "" and code ~= nil and code ~= 0
		if text == "" then
			text = empty_fail and T("[exit {code}]", { code = code }) or T("(no output)")
		end
		local head = ui.Line({
			ui.Span("! "):hl(code == 0 and "MareAccent" or "MareError"),
			ui.Span(cmd):hl("MareToolName"),
			ui.Span((not empty_fail and code ~= nil and code > 0) and T(" (exit {code})", { code = code }) or "")
				:hl("MareError"),
		})
		local function node(expanded)
			local b = U.ToolCall:result_text(text, code ~= 0, true)
			if not expanded then
				b = ui.Clip(b, cfg.preview_lines)
			end
			return ui.Lines({ head, U.ToolCall:body(b) })
		end
		push_done("tool", { node = node(false), expanded = node(true) })
	end

	--- a user-role message that isn't the user's prompt, shown as a notice: its first line
	--- (a finished background job, …). Model-only markers never show their raw text:
	--- `<turn_aborted>` reads "Interrupted" (unless the answer it follows already does), and
	--- `context_disclosure` messages (`<system-reminder>`, …) stay hidden from the transcript.
	local function notice_lines_node(text)
		local ascii = U.icon_set and U.icon_set() == "ascii"
		local glyph = ascii and "i " or "ℹ "
		local out = {}
		local idx = 0
		for line in (tostring(text) .. "\n"):gmatch("(.-)\n") do
			idx = idx + 1
			if idx == 1 then
				out[#out + 1] = ui.Paragraph(
					ui.Line({ ui.Span(glyph):hl("MareAccent"), ui.Span(line):hl("MareMuted") }),
					{ ui.Span("  ") }
				)
			elseif line ~= "" then
				out[#out + 1] = ui.Paragraph(
					ui.Line({ ui.Span("  "):hl("MareMuted"), ui.Span(line):hl("MareMuted") }),
					{ ui.Span("  ") }
				)
			end
		end
		return #out == 1 and out[1] or ui.Lines(out)
	end

	local function summarize_subagent_notice(visible)
		local sid, detail = string.match(visible, "^%[subagent ([^%s%]]+) finished: ([^%]]+)%]")
		if not sid or not detail then
			return nil
		end
		local status_part, label = string.match(detail, "^(.-) — (.+)$")
		if not status_part then
			status_part = detail
		end
		status_part = string.gsub(status_part, " %(output truncated:.-%)$", T(" (truncated)"))
		local resolved = trim_non_empty(label)
		if not resolved then
			local looked = resolve_subagent_name(sid)
			if looked and looked ~= sid then
				resolved = looked
			else
				resolved = string.sub(sid, 1, 8)
			end
		end
		return T("Subagent {name} {status}", { name = resolved, status = status_part })
	end

	local function push_notification(m)
		if m.context_disclosure then
			return
		end
		if m.turn_aborted then
			if not S.interrupted_shown then
				push_interrupted()
			end
			S.interrupted_shown = false
			return
		end
		local visible = projector.notification_visible_text(m)
		if not visible or visible == "" then
			return
		end
		local trimmed = string.gsub(visible, "\n+$", "")
		local first = string.match(trimmed, "^[^\n]*") or ""
		if string.sub(first, 1, 16) == "[background job " then
			push_done("info", {
				node = notice_lines_node(first),
				expanded = trimmed ~= first and notice_lines_node(trimmed) or nil,
			})
			return
		end
		local subagent_line = summarize_subagent_notice(trimmed)
		if subagent_line then
			push_done("info", {
				node = notice_lines_node(subagent_line),
				expanded = notice_lines_node(trimmed),
			})
			return
		end
		push_done("info", { node = notice_lines_node(trimmed) })
	end

	local function render_assistant(text)
		local r = U.get_renderer("message:assistant")
		local ok, node
		if r and r.compact then
			ok, node = pcall(r.compact, text)
		elseif U.AssistantMessage.render then
			ok, node = pcall(U.AssistantMessage.render, U.AssistantMessage, text)
		end
		return ok and node or nil
	end

	local function append_citations(text, citations)
		if type(citations) ~= "table" or #citations == 0 then
			return text
		end
		local seen, lines = {}, {}
		for _, c in ipairs(citations) do
			if type(c) == "table" and type(c.url) == "string" and c.url ~= "" and not seen[c.url] then
				seen[c.url] = true
				local label = (type(c.title) == "string" and c.title ~= "") and c.title or c.url
				lines[#lines + 1] = ("- [%s](%s)"):format(label, c.url)
			end
		end
		if #lines == 0 then
			return text
		end
		local sep = (text == "" or text:sub(-1) == "\n") and "\n" or "\n\n"
		return text .. sep .. T("Sources:") .. "\n" .. table.concat(lines, "\n")
	end

	local function invoke_custom_renderer(label, compact_fn, expanded_fn, payload, block_kind)
		local ok, node = pcall(compact_fn, payload, { expanded = false })
		if not ok then
			push_done("error", { node = U.Notice:render(label .. ": " .. clean_error(node), "error") })
			return true
		end
		if node == nil then
			return false
		end
		local exp_node
		if expanded_fn then
			local eok, en = pcall(expanded_fn, payload, { expanded = true })
			if eok then
				exp_node = en
			end
		end
		push_done(block_kind, { node = node, expanded = exp_node })
		return true
	end

	local function render_custom_message(m)
		if m.display == false then
			return
		end
		local msg_svc = ctx:get("message")
		local spec = msg_svc and msg_svc:get_type(m.custom_type)
		local compact_fn = spec and (spec.compact or spec.render)
		local expanded_fn = spec and (spec.expanded or spec.render or compact_fn)
		if compact_fn then
			local rendered = invoke_custom_renderer(
				T("message renderer error ({type})", { type = tostring(m.custom_type) }),
				compact_fn,
				expanded_fn,
				m,
				"custom"
			)
			if rendered then
				return
			end
		end
		local md = U.transform_markdown(user_text(m), {
			message_type = "custom",
			is_streaming = false,
			available_width = U.width(),
			created_at_ms = m.timestamp,
		})
		local head = ui.Line({ ui.Span("[" .. tostring(m.custom_type or "custom") .. "]"):hl("MareAccent") })
		local body = ui.Indent("  ", ui.Markdown(md))
		push_done("custom", { node = ui.Lines({ head, body }) })
	end

	local function render_custom_entry(e)
		if type(e) ~= "table" or type(e.kind) ~= "string" then
			return
		end
		local r = U.get_entry_renderer(e.kind)
		if not r or not (r.compact or r.expanded) then
			return
		end
		invoke_custom_renderer(
			T("entry renderer error ({kind})", { kind = tostring(e.kind) }),
			r.compact or r.expanded,
			r.expanded or r.compact,
			e,
			"entry"
		)
	end

	return {
		user_text = user_text,
		push_user = push_user,
		push_interrupted = push_interrupted,
		parse_shell = parse_shell,
		push_shell = push_shell,
		push_notification = push_notification,
		render_assistant = render_assistant,
		append_citations = append_citations,
		render_custom_message = render_custom_message,
		render_custom_entry = render_custom_entry,
	}
end
