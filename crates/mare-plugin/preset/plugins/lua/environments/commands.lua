-- environments.commands: `/env` slash command formatting (display-width columns).
local T = mare.i18n.bind("environments")

local function pad_right(s, width)
	local w = mare.text.width(s)
	if w >= width then
		return s
	end
	return s .. string.rep(" ", width - w)
end

local function trunc_left(s, max_w)
	if mare.text.width(s) <= max_w then
		return s
	end
	if max_w <= 1 then
		return "…"
	end
	local starts = {}
	for pos in utf8.codes(s) do
		starts[#starts + 1] = pos
	end
	for i = 2, #starts do
		local cand = "…" .. s:sub(starts[i])
		if mare.text.width(cand) <= max_w then
			return cand
		end
	end
	return "…"
end

local function format_table(rows, current_id, max_width)
	if #rows == 0 then
		return T(
			"No remote environments configured.\nLocal surfaces: web, MCP, hooks. When bound remote, @path and !cmd run on the target (@ completion is off; /add-dir, local project instructions, and local skills are disabled)."
		)
	end
	local headers = { "", "ID", "KIND", "CWD", "STATUS", "VERSION" }
	local data = { headers }
	for _, r in ipairs(rows) do
		data[#data + 1] = {
			r.current and "*" or " ",
			tostring(r.env_id or ""),
			tostring(r.kind or ""),
			tostring(r.cwd or ""),
			tostring(r.status or ""),
			tostring(r.executor_version or "-"),
		}
	end
	local widths = { 1, 2, 4, 3, 6, 7 }
	for _, cols in ipairs(data) do
		for i = 1, #cols do
			local w = mare.text.width(cols[i])
			if w > widths[i] then
				widths[i] = w
			end
		end
	end
	if max_width then
		local sep_w = (#headers - 1) * 2
		local other_w = widths[1] + widths[2] + widths[3] + widths[5] + widths[6] + sep_w
		local cwd_cap = math.max(8, max_width - other_w)
		if widths[4] > cwd_cap then
			widths[4] = cwd_cap
			for i = 2, #data do
				data[i][4] = trunc_left(data[i][4], cwd_cap)
			end
		end
	end
	local lines = {}
	for _, cols in ipairs(data) do
		local parts = {}
		for i = 1, #cols do
			parts[i] = (i == #cols) and cols[i] or pad_right(cols[i], widths[i])
		end
		lines[#lines + 1] = table.concat(parts, "  ")
	end
	if current_id then
		lines[#lines + 1] = ""
		lines[#lines + 1] = T(
			"Bound to {env}. Still local: web, MCP, hooks. @path and !cmd run on {env} (@ completion is off; /add-dir, local project instructions, and local skills are disabled). Remote write, edit, apply_patch, bash and !cmd run without a sandbox (bash: foreground only).",
			{ env = current_id }
		)
	end
	return table.concat(lines, "\n")
end

return function(_state, _ensure_declare, ensure_binding, ensure_context)
	local function show(text, level)
		if mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.notify then
			pcall(mare.ui.notify, text, level or "info")
		else
			io.stdout:write(text, "\n")
		end
	end

	local function show_table(text)
		if mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.overlay then
			local lines = {}
			local in_note = false
			for line in (text .. "\n"):gmatch("(.-)\n") do
				if line == "" then
					in_note = true
					lines[#lines + 1] = ui.Gap()
				elseif in_note then
					lines[#lines + 1] = ui.Paragraph(ui.Line({ ui.Span(line) }))
				else
					lines[#lines + 1] = ui.Line({ ui.Span(line) })
				end
			end
			pcall(mare.ui.overlay, "Environments", ui.Lines(lines))
		else
			show(text, "info")
		end
	end

	local function run(raw_args)
		local trimmed = tostring(raw_args or ""):match("^%s*(.-)%s*$")
		local parts = {}
		for tok in trimmed:gmatch("%S+") do
			parts[#parts + 1] = tok
		end
		local cmd = parts[1] or "list"
		local binding = ensure_binding()
		if cmd == "list" or cmd == "status" then
			local cur = binding.current()
			local current_id = (cur and cur.env_id ~= "local") and cur.env_id or nil
			local rows = binding.list()
			local is_overlay = mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.overlay
			local text = format_table(rows, current_id, is_overlay and 72 or nil)
			if cmd == "status" and current_id then
				local snap = ensure_context().snapshot()
				if snap.error then
					text = text .. "\nLast error: " .. tostring(snap.error)
				end
			end
			if #rows == 0 and current_id == nil then
				show(text, "info")
			else
				show_table(text)
			end
			return text
		elseif cmd == "use" then
			local id = parts[2]
			if not id then
				local msg = "Usage: /env use <id> [cwd]"
				show(msg, "warning")
				return msg
			end
			local ok, err = binding.use(id, parts[3])
			if not ok then
				show(tostring(err), "error")
				return tostring(err)
			end
			local msg = id == "local" and "Switched to local environment." or ("Bound to environment %s."):format(id)
			show(msg, "info")
			return msg
		elseif cmd == "reconnect" then
			local ok, err = binding.reconnect()
			if not ok then
				show(tostring(err), "error")
				return tostring(err)
			end
			local msg = ("Reconnecting to %s."):format(binding.current().env_id)
			show(msg, "info")
			return msg
		else
			local msg = "Usage: /env [list|status|use <id> [cwd]|reconnect]"
			show(msg, "warning")
			return msg
		end
	end

	return {
		run = run,
		format_table = format_table,
	}
end
