-- ui.tool_denied: a refused tool call: tells a denied / blocked result apart and draws it as
-- "✗ Tool args — denied: reason"; part of the `ui` plugin, constructed by ui.transcript.
local T = mare.i18n.bind("ui")

return function(deps)
	local ctx, U, unwrap_call_tool = deps.ctx, deps.U, deps.unwrap_call_tool

	local function is_denied_result(res)
		if type(res) ~= "table" then
			return false
		end
		if type(res.details) == "table" and res.details.denied == true then
			return true
		end
		if not res.is_error then
			return false
		end
		local txt = require("mare_lib").tool_result_text(res)
		return txt == "Tool call denied"
			or string.sub(txt, 1, 17) == "Tool call denied:"
			or string.sub(txt, 1, 18) == "Tool call denied ("
			or string.sub(txt, 1, 17) == "Tool call denied "
			or string.sub(txt, 1, 18) == "Tool call blocked:"
	end

	local function denied_reason(res)
		if type(res) ~= "table" then
			return nil
		end
		if type(res.details) == "table" and type(res.details.reason) == "string" and res.details.reason ~= "" then
			return mare.text.sanitize(res.details.reason)
		end
		local txt = require("mare_lib").tool_result_text(res)
		local body = string.gsub(txt, "%.%s+Do not retry[^%.]*%.?$", "")
		local reason = body:match("^Tool call denied by the user:%s*(.+)$")
			or body:match("^Tool call denied:%s*(.+)$")
			or body:match("^Tool call denied %((.+)%)$")
			or body:match("^Tool call blocked:%s*(.+)$")
		if not reason then
			local trimmed = body:match("^%s*(.-)%s*$") or ""
			if
				trimmed ~= ""
				and not trimmed:match("^Tool call denied%.?$")
				and not trimmed:match("^Tool call denied by the user%.?$")
			then
				reason = trimmed:match("^[^\r\n]+")
			end
		end
		reason = reason and reason:match("^%s*(.-)%s*$") or nil
		if reason and reason ~= "" then
			return mare.text.trunc_width(mare.text.sanitize(reason), 120)
		end
		return nil
	end

	local function denied_node(call, res, expanded)
		local display_call, source = unwrap_call_tool(call)
		local tools_svc = ctx and ctx:get("tools") or nil
		local def = tools_svc and tools_svc.get and tools_svc:get(display_call.name) or nil
		local summary
		if def and def.summary then
			local ok, s = pcall(def.summary, display_call.arguments or {})
			if ok and type(s) == "string" and s ~= "" then
				summary = s
			end
		end
		if not summary then
			local args = display_call.arguments or {}
			local target = args.file_path or args.path or args.command
			if type(target) == "string" and target ~= "" then
				summary = ("%s(%s)"):format(display_call.name, mare.text.trunc_width(target, 60))
			else
				summary = ("%s(%s)"):format(
					display_call.name,
					mare.text.trunc_width(display_call.arguments and mare.json.encode(display_call.arguments) or "", 60)
				)
			end
		end
		local raw_name, arg = string.match(summary, "^([%w_%-%.:]+)%((.*)%)$")
		local tool_label = raw_name or display_call.name or "tool"
		if tool_label:match("^[a-z]") then
			tool_label = string.upper(string.sub(tool_label, 1, 1)) .. string.sub(tool_label, 2)
		end
		local ascii = U.icon_set and U.icon_set() == "ascii"
		local spans = {
			ui.Span(ascii and "x " or "✗ "):hl("MareToolError"),
			ui.Span(tool_label):hl("MareToolName"),
		}
		if arg and arg ~= "" then
			local is_file = raw_name
				and U.ToolCall
				and U.ToolCall.file_tools
				and U.ToolCall.file_tools[string.lower(raw_name)]
			local arg_style = is_file and ui.filetype_style(arg) or "MareToolArgs"
			spans[#spans + 1] = ui.Span(" "):hl("MareToolArgs")
			spans[#spans + 1] = ui.Span(mare.text.sanitize(arg)):hl(arg_style)
		end
		if type(source) == "string" and source ~= "" then
			spans[#spans + 1] = ui.Span(T(" via {source}", { source = source })):hl("MareDim")
		end
		local reason = denied_reason(res)
		local suffix = reason and T(" — denied: {reason}", { reason = reason }) or T(" — denied")
		spans[#spans + 1] = ui.Span(suffix):hl("MareToolError")
		local head = ui.Paragraph(ui.Line(spans), { ui.Span("  ") })
		if not expanded then
			return head
		end
		local full_txt = res and mare.text.sanitize(require("mare_lib").tool_result_text(res)) or ""
		if full_txt ~= "" then
			return ui.Lines({
				head,
				U.ToolCall:body(ui.Paragraph(ui.Line({ ui.Span(full_txt):hl("MareError") }))),
			})
		end
		return head
	end

	return { is_denied_result = is_denied_result, denied_node = denied_node }
end
