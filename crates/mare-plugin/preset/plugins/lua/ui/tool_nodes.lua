-- ui.tool_nodes: tool-call nodes (exploration group, bash command, generic tool card);
-- part of the `ui` plugin (plugins/ui.lua), loaded at the start of its apply.
local T = mare.i18n.bind("ui")

return function(D)
	local ctx, cfg, U = D.ctx, D.cfg, D.U

	local mare_lib = require("mare_lib")
	local result_text, clean_error = mare_lib.tool_result_text, mare_lib.clean_error

	local function tool_def(name)
		local tools_service = ctx and ctx:get("tools") or nil
		return tools_service and tools_service:get(name)
	end

	--- Unwrap `call_tool` into the inner real tool call for display so UI cards and transcripts
	--- show the target tool as primary with `call_tool` only as a subtle source marker.
	local function unwrap_call_tool(call)
		if
			type(call) == "table"
			and call.name == "call_tool"
			and type(call.arguments) == "table"
			and type(call.arguments.name) == "string"
			and call.arguments.name ~= ""
		then
			local inner_args = call.arguments.arguments
			if type(inner_args) == "string" then
				local ok, decoded = pcall(mare.json.decode, inner_args)
				inner_args = (ok and type(decoded) == "table") and decoded or {}
			elseif type(inner_args) ~= "table" then
				inner_args = {}
			end
			return { id = call.id, name = call.arguments.name, arguments = inner_args }, "call_tool"
		end
		return call, nil
	end

	local function summary_of(call)
		local d = tool_def(call.name)
		if d and d.summary then
			local ok, s = pcall(d.summary, call.arguments or {})
			if ok and s then
				return s
			end
		end
		local args = call.arguments and mare.json.encode(call.arguments) or ""
		return ("%s(%s)"):format(call.name, mare.text.trunc_width(args, 60))
	end

	local function custom_tool_renderer(name, expanded)
		local r = name and ui.get_renderer("tool:" .. name) or nil
		if not r then
			return nil
		end
		return expanded and (r.expanded or r.compact) or r.compact
	end

	local function has_custom_tool_render()
		return U.has_custom_tool_call ~= nil and U.has_custom_tool_call("render")
	end

	local function has_custom_tool_header()
		return U.has_custom_tool_call ~= nil and U.has_custom_tool_call("header")
	end

	local function should_bypass_group(call)
		if has_custom_tool_render() then
			return true
		end
		local display_call = unwrap_call_tool(call)
		return custom_tool_renderer(display_call and display_call.name, false) ~= nil
	end

	local function tool_node(call, res, expanded, live)
		local display_call, source = unwrap_call_tool(call)
		local info = {
			summary = summary_of(display_call),
			tool = tool_def(display_call.name),
			live = live,
			source = source,
		}
		if res then
			info.text = result_text(res)
			if
				res.is_error
				and not (display_call.name == "bash" and type(res.details) == "table" and res.details.code ~= nil)
			then
				local text = clean_error(info.text)
				text = text:gsub("^denied:%s*", ""):gsub("^WEB_[%u_]+:%s*", ""):gsub("%s*%(os error %d+%)", "")
				info.text = text
			end
		end
		local ok, node = pcall(U.ToolCall.render, U.ToolCall, display_call, res, expanded, info)
		if ok then
			if info.text and info.text:find("[sandbox: PARTIAL; unavailable: fs_deny_read]", 1, true) then
				return ui.Lines({ node, ui.Line({ ui.Span("  PARTIAL: fs_deny_read"):hl("MareError") }) })
			end
			return node
		end
		mare.log("debug", ("tool render error for %s: %s"):format(tostring(display_call.name), tostring(node)))
		return ui.Line({
			ui.Span(
				((U.icon_set and U.icon_set() == "ascii") and "* " or "● ")
					.. info.summary
					.. "  "
					.. T("(render error: {err})", { err = clean_error(node) })
			):hl("MareError"),
		})
	end

	--- " (exit N)" for a failed command, " (failed)" for any other failed call, "" otherwise
	local function failure_note(res)
		if not (res and res.is_error) then
			return ""
		end
		local code = type(res.details) == "table" and tonumber(res.details.code) or nil
		if code and code ~= 0 then
			return T(" (exit {code})", { code = code })
		end
		return T(" (failed)")
	end

	local function group_node(group, expanded)
		if expanded then
			local nodes = {}
			for _, it in ipairs(group.items) do
				nodes[#nodes + 1] = tool_node(it.call, it.res, true)
			end
			return ui.Lines(nodes)
		end
		local running, failed, partial = false, false, false
		for _, it in ipairs(group.items) do
			if not it.res then
				running = true
			elseif it.res.is_error then
				failed = true
			end
			if it.res and result_text(it.res):find("[sandbox: PARTIAL; unavailable: fs_deny_read]", 1, true) then
				partial = true
			end
		end
		-- merge consecutive calls of the same kind into one line ("Read a.rs, b.rs")
		local lines, prev = {}, nil
		local verbs = { Read = T("Read"), ListFiles = T("List"), Search = T("Search") }
		for _, it in ipairs(group.items) do
			local label = it.label and tostring(it.label) or it.call.name
			local note = failure_note(it.res)
			if note ~= "" then
				-- a failed call gets a line of its own, in the error style, with its exit code
				prev = nil
				lines[#lines + 1] = { kind = it.kind, labels = { label }, note = note }
			elseif prev and prev.kind == it.kind and it.kind == "Read" then
				prev.labels[#prev.labels + 1] = label
			else
				prev = { kind = it.kind, labels = { label } }
				lines[#lines + 1] = prev
			end
		end
		local body = {}
		local hidden = math.max(0, #lines - cfg.group_lines)
		if hidden > 0 then
			local rest = {}
			for i = hidden + 1, #lines do
				rest[#rest + 1] = lines[i]
			end
			lines = rest
		end
		local ascii = U.icon_set and U.icon_set() == "ascii"
		for i, l in ipairs(lines) do
			body[#body + 1] = ui.Line({
				ui.Span(i == 1 and (ascii and "  `- " or "  └ ") or "    "):hl("MareToolGutter"),
				ui.Span(verbs[l.kind] .. " "):hl(l.note and "MareError" or "MareToolName"),
				ui.Span(table.concat(l.labels, ", ")):hl(l.note and "MareError" or "MareToolArgs"),
				ui.Span(l.note or ""):hl("MareError"),
			})
		end
		-- the header counts what was read / searched / listed (plugins/lua/ui/explore_summary.lua)
		local summary = require("ui.explore_summary").text(group.items, running)
		if partial then
			summary = summary .. (ascii and " - PARTIAL: fs_deny_read" or " · PARTIAL: fs_deny_read")
		end
		local state = running and "running" or (failed and "error" or "ok")
		local head
		if has_custom_tool_header() then
			head = U.ToolCall:header(summary, state)
		else
			head = running and U.ToolCall:running({ ui.Span(summary):hl("MareToolName") })
				or ui.Line({
					ui.Span(ascii and "* " or "● "):hl(failed and "MareToolError" or "MareToolOk"),
					ui.Span(summary):hl("MareToolName"),
				})
		end
		if hidden > 0 then
			table.insert(
				body,
				1,
				ui.Line({
					ui.Span(
						ascii and T("    ... {count} earlier", { count = hidden })
							or T("    … {count} earlier", { count = hidden })
					):hl("MareDim"),
				})
			)
		end
		table.insert(body, 1, head)
		return ui.Lines(body)
	end

	--- single command: "Running cmd" → "Ran cmd", wrapped lines prefixed " │ ",
	--- output clipped to its last lines with a "… N more lines" hint above them (ctrl+o / ctrl+t
	--- show everything); a failed command has the error style and its exit code
	local function bash_node(call, res, expanded, live)
		local display_call, source = unwrap_call_tool(call)
		if has_custom_tool_render() or custom_tool_renderer(display_call.name, expanded) ~= nil then
			return tool_node(call, res, expanded, live)
		end
		local args = (type(display_call) == "table" and type(display_call.arguments) == "table")
				and display_call.arguments
			or nil
		local raw_cmd = args and args.command
		local cmd
		if raw_cmd == nil then
			cmd = ""
		elseif type(raw_cmd) == "string" then
			cmd = raw_cmd
		else
			local ok, encoded = pcall(mare.json.encode, raw_cmd)
			cmd = (ok and type(encoded) == "string") and encoded or tostring(raw_cmd)
		end
		local cmd_lines = {}
		for l in string.gmatch(cmd .. "\n", "(.-)\n") do
			cmd_lines[#cmd_lines + 1] = l
		end
		local state = res == nil and "running" or (res.is_error and "error" or "ok")
		local ascii = U.icon_set and U.icon_set() == "ascii"
		local out = {}
		if has_custom_tool_header() then
			out[1] = U.ToolCall:header(summary_of(display_call), state, source)
		else
			local head_spans = {
				ui.Span(state == "running" and T("Running ") or T("Ran ")):hl("MareToolName"),
				ui.Span(cmd_lines[1] or ""),
			}
			if state == "error" then
				head_spans[#head_spans + 1] = ui.Span(failure_note(res)):hl("MareError")
			end
			out[1] = state == "running" and U.ToolCall:running(head_spans)
				or ui.Line({
					ui.Span(ascii and "* " or "● "):hl(state == "error" and "MareToolError" or "MareToolOk"),
					table.unpack(head_spans),
				})
		end
		if #cmd_lines > 1 then
			local gutter = ui.Span(ascii and "  | " or "  │ "):hl("MareToolGutter")
			local rest = {}
			for i = 2, #cmd_lines do
				rest[#rest + 1] = ui.Line({ ui.Span(cmd_lines[i]) })
			end
			local tail = ui.Lines(rest)
			if not expanded then
				local keep = math.max(0, (tonumber(cfg.preview_lines) or 1) - 1)
				if #rest > keep then
					tail = ui.Clip(tail, keep, false)
				end
			end
			out[#out + 1] = ui.Indent({ gutter }, tail, { gutter })
		end
		local text
		if live ~= nil then
			text = live
		else
			text = (res and result_text(res)) or ""
			text = string.gsub(mare.text.sanitize(text), "%s+$", "")
		end
		if text ~= "" then
			local para =
				ui.Paragraph(ui.Line({ ui.Span(text):hl(state == "error" and "MareError" or "MareToolResult") }))
			-- the last lines, not the first: the end of a command's output is what tells
			-- how it went
			out[#out + 1] = U.ToolCall:body(expanded and para or ui.Clip(para, cfg.preview_lines, true))
		elseif res then
			out[#out + 1] = U.ToolCall:body(ui.Line({ ui.Span(T("(no output)")):hl("MareDim") }))
		end
		return ui.Lines(out)
	end

	--- Prefix a Read/ListFiles exploration-group label with `"local:"` for this session's
	--- local spill file or `"<env_id>:"` for remote calls when bound to a remote environment.
	local function target_label(kind, label, call)
		if (kind ~= "Read" and kind ~= "ListFiles") or type(label) ~= "string" or label == "" then
			return label
		end
		local envs = ctx and ctx:get("environments") or nil
		local b = envs and envs.child_binding and envs:child_binding() or nil
		if not (b and b.env_id and b.env_id ~= "local") then
			return label
		end
		local sess = ctx and ctx:get("session") or nil
		local sid = sess and sess.info and sess:info().session_id or nil
		if
			kind == "Read"
			and type(call) == "table"
			and type(call.arguments) == "table"
			and require("mare_lib.local_spill").is_local_spill_path(call.arguments.path, sid)
		then
			return "local:" .. label
		end
		return b.env_id .. ":" .. label
	end

	return {
		group_node = group_node,
		bash_node = bash_node,
		tool_node = tool_node,
		unwrap_call_tool = unwrap_call_tool,
		should_bypass_group = should_bypass_group,
		target_label = target_label,
	}
end
