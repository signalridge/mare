-- /report: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /report. Runs inline in the commands plugin's env and
-- returns the receipt text. Writes one redacted Markdown file under <state>/reports/.
local T = mare.i18n.bind("commands")
local BUG_REPORT_URL = "https://github.com/signalridge/mare/issues/new?template=bug-report.yml"
local MAX_LOG_LINES = 200
local MAX_CRASH_LINES = 200
local MAX_MESSAGES = 10
local MAX_BLOCK_BYTES = 2048
local MAX_SUFFIX_ATTEMPTS = 100

local function is_name_byte(b)
	if not b then
		return false
	end
	return (b >= 48 and b <= 57) -- 0-9
		or (b >= 65 and b <= 90) -- A-Z
		or (b >= 97 and b <= 122) -- a-z
		or b == 46 -- .
		or b == 45 -- -
		or b == 95 -- _
		or b >= 128 -- non-ASCII byte
end

local function is_home_boundary(text, pos)
	local b = string.byte(text, pos)
	if not b then
		return true
	end
	if b == 46 then -- .
		-- A trailing sentence period ends the path, while ".bak" continues a sibling name.
		local next_b = string.byte(text, pos + 1)
		return not next_b or not is_name_byte(next_b)
	end
	return not is_name_byte(b)
end

local function collapse_home(text, home)
	if type(home) ~= "string" or home == "" then
		return text
	end
	local trimmed = string.gsub(home, "[/\\]+$", "")
	if trimmed == "" or string.match(trimmed, "^[A-Za-z]:$") then
		return text
	end
	local seen, forms = {}, {}
	local function add_form(f)
		if f ~= "" and not seen[f] then
			seen[f] = true
			forms[#forms + 1] = f
		end
	end
	add_form(trimmed)
	add_form((string.gsub(trimmed, "\\", "/")))
	local backslash = string.gsub(trimmed, "/", "\\")
	add_form(backslash)
	add_form((string.gsub(backslash, "\\", "\\\\")))
	table.sort(forms, function(a, b)
		return #a > #b
	end)
	for _, form in ipairs(forms) do
		local out, init = {}, 1
		while true do
			local s, e = string.find(text, form, init, true)
			if not s then
				out[#out + 1] = string.sub(text, init)
				break
			end
			if is_home_boundary(text, e + 1) then
				out[#out + 1] = string.sub(text, init, s - 1)
				out[#out + 1] = "~"
			else
				out[#out + 1] = string.sub(text, init, e)
			end
			init = e + 1
		end
		text = table.concat(out)
	end
	return text
end

local function clean_err(err)
	local msg = require("mare_lib").clean_error(err):gsub("%s*%(os error %d+%)", "")
	return msg ~= "" and msg or tostring(err)
end

local REDACTED_OPTION_KEYS = {
	["webserver.token"] = true,
	["webserver.host"] = true,
	["webserver.port"] = true,
	["webserver.trusted_hosts"] = true,
	["webserver.allowed_origins"] = true,
}

local function format_option_value(v, key)
	if key and REDACTED_OPTION_KEYS[key] then
		return "[REDACTED]"
	end
	if v == nil then
		return "nil"
	end
	if type(v) == "table" then
		local ok, encoded = pcall(mare.json.encode, v)
		return ok and encoded or "[unavailable]"
	end
	return tostring(v)
end

local function read_tail(path, max_lines)
	local window = mare.fs.read_window(path, { offset = 1, limit = 1 })
	if not window then
		return nil
	end
	return mare.fs.read_window(path, { offset = math.max(1, window.total - (max_lines - 1)), limit = max_lines })
end

local function newest_crash_report()
	local crashes = {}
	for _, e in ipairs(mare.fs.list(mare.paths.crashes) or {}) do
		if e.kind == "dir" and string.match(e.name, "^%d+$") then
			crashes[#crashes + 1] = e.name
		end
	end
	table.sort(crashes, function(a, b)
		return tonumber(a) > tonumber(b)
	end)
	if #crashes == 0 then
		return nil, nil
	end
	local path = mare.paths.crashes .. "/" .. crashes[1] .. "/report.txt"
	local body = mare.fs.read_window(path, { offset = 1, limit = MAX_CRASH_LINES })
	if not body then
		return path, nil
	end
	return path, body.lines or {}
end

local function fail(msg, ui_msg)
	if ui.connected and ui.connected() then
		ui.notify(ui_msg or msg, "error")
	end
	return false, msg
end

local function collect_report(ctx, include_session)
	local checks = require("commands.doctor_checks").collect(ctx)
	mare.ui.working(T("Collecting report"))

	local terminal = "unknown"
	for _, c in ipairs(checks) do
		if c.name == "terminal" then
			terminal = c.detail or "unknown"
			break
		end
	end
	local llm = ctx:get("llm")
	local model = llm and llm:current()
	local session_svc = ctx:get("session")
	local sinfo = session_svc and session_svc.info and session_svc:info() or nil
	local agent = ctx:get("agent")
	local msgs = {}
	if agent and agent.list_messages then
		local okm, res = pcall(agent.list_messages, agent)
		if okm and type(res) == "table" and type(res.data) == "table" then
			msgs = res.data
		end
	end
	local channel = mare.install and mare.install.channel and mare.install.channel() or "unknown"
	local out = {
		"# mare report",
		"Bug report form: " .. BUG_REPORT_URL,
		"created: " .. os.date("!%Y-%m-%dT%H:%M:%SZ"),
		("mare %s (api %s) · %s/%s · install: %s · mode: %s"):format(
			mare.version,
			mare.api_version,
			mare.os,
			mare.arch,
			channel,
			mare.mode
		),
		"terminal: " .. terminal,
		"model: " .. (model and model.ref or "none"),
		("session: %s · %d messages"):format(sinfo and sinfo.session_id or "none", #msgs),
		"",
		"## Checks",
	}
	for _, c in ipairs(checks) do
		local mark = c.ok and "✓" or (c.warn and "!" or "✗")
		out[#out + 1] = ("%s %s  %s"):format(mark, c.name, c.detail or "")
	end

	out[#out + 1] = ""
	out[#out + 1] = "## Plugins"
	local plugins = mare.plugins and mare.plugins.list and mare.plugins.list() or {}
	if #plugins == 0 then
		out[#out + 1] = "none"
	else
		for _, st in ipairs(plugins) do
			local state = st.active and "active" or (st.disabled and "disabled" or "inactive")
			local origin = st.origin or "unknown"
			local failure = st.failure
					and (" · failure: " .. tostring(st.failure.summary or st.failure.error or "failed"))
				or ""
			out[#out + 1] = ("- %s (%s, %s)%s"):format(st.name, origin, state, failure)
		end
	end

	out[#out + 1] = ""
	out[#out + 1] = "## Packages"
	if mare.plugins and mare.plugins.list_installed then
		local okp, packages = pcall(mare.plugins.list_installed, { manifest = true })
		if not okp then
			out[#out + 1] = "unavailable: " .. clean_err(packages)
		elseif not packages or #packages == 0 then
			out[#out + 1] = "none"
		else
			for _, p in ipairs(packages) do
				local commit = p.commit and string.sub(p.commit, 1, 12) or "none"
				local ver = p.manifest and p.manifest.version or nil
				local ver_s = (ver and ver ~= "") and (" v" .. ver) or ""
				local dirty = p.dirty and " (dirty)" or ""
				local problem = p.problem and (" · problem: " .. tostring(p.problem)) or ""
				out[#out + 1] = ("- %s (%s)%s%s%s"):format(p.display or p.name, commit, ver_s, dirty, problem)
			end
		end
	else
		out[#out + 1] = "none"
	end

	out[#out + 1] = ""
	out[#out + 1] = "## Options set"
	local sources = mare.config_sources and mare.config_sources() or {}
	local keys = {}
	for k in pairs(sources) do
		keys[#keys + 1] = k
	end
	table.sort(keys)
	if #keys == 0 then
		out[#out + 1] = "none"
	else
		local described = mare.config_describe and mare.config_describe(keys) or {}
		for _, k in ipairs(keys) do
			local d = described[k]
			local s = sources[k]
			local where = s and s.where and (s.layer .. " " .. s.where) or (s and s.layer or "unknown")
			out[#out + 1] = ("- %s = %s (%s)"):format(k, format_option_value(d and d.effective, k), where)
		end
	end

	out[#out + 1] = ""
	out[#out + 1] = "## Shared log (last "
		.. MAX_LOG_LINES
		.. " lines of mare.log; every mare process writes it, so lines may come from other sessions and projects)"
	local log_window = read_tail(mare.paths.log .. "/mare.log", MAX_LOG_LINES)
	if log_window and #(log_window.lines or {}) > 0 then
		out[#out + 1] = "```"
		for _, line in ipairs(log_window.lines) do
			out[#out + 1] = line
		end
		out[#out + 1] = "```"
	else
		out[#out + 1] = "none"
	end

	out[#out + 1] = ""
	local crash_path, crash_lines = newest_crash_report()
	if crash_lines then
		out[#out + 1] = ("## Newest crash report (first %d lines of %s)"):format(MAX_CRASH_LINES, crash_path)
		out[#out + 1] = "```"
		for _, line in ipairs(crash_lines) do
			out[#out + 1] = line
		end
		out[#out + 1] = "```"
	elseif crash_path then
		out[#out + 1] = "## Newest crash report"
		out[#out + 1] = "none (no report.txt)"
	else
		out[#out + 1] = "## Newest crash report"
		out[#out + 1] = "none"
	end

	if include_session then
		out[#out + 1] = ""
		out[#out + 1] = ("## Recent messages (last %d)"):format(MAX_MESSAGES)
		out[#out + 1] = ""
		local rendered = require("commands.transcript_md").render(msgs, {
			last = MAX_MESSAGES,
			max_block_bytes = MAX_BLOCK_BYTES,
		})
		out[#out + 1] = rendered ~= "" and rendered or "none"
	end

	return table.concat(out, "\n") .. "\n"
end

return function(ctx, args)
	if args ~= "" and args ~= "session" then
		return fail("Usage: /report [session]", T("Usage: /report [session]"))
	end
	local include_session = args == "session"
	mare.ui.working(T("Collecting report"))
	local okc, content = pcall(collect_report, ctx, include_session)
	mare.ui.working(nil)
	if not okc then
		local err = clean_err(content)
		return fail("Report failed: " .. err, T("Report failed: {err}", { err = err }))
	end
	local home = mare.env and mare.env.home or nil
	content = collapse_home(mare.text.redact(content), home)

	local dir = mare.paths.state .. "/reports"
	local okd, derr = pcall(mare.fs.mkdir, dir)
	if not okd then
		local err = clean_err(derr)
		return fail("Report failed: " .. err, T("Report failed: {err}", { err = err }))
	end
	local stem = mare.date("%Y%m%d-%H%M%S")
	local path, okw, werr, kind
	for n = 1, MAX_SUFFIX_ATTEMPTS do
		local suffix = n == 1 and "" or ("-" .. n)
		path = dir .. "/" .. stem .. suffix .. ".md"
		okw, werr, kind = mare.fs.write(path, content, { mode = 384, create_new = true })
		if okw or kind ~= "already_exists" then
			break
		end
	end
	if not okw then
		local err = clean_err(werr)
		return fail("Report failed: " .. err, T("Report failed: {err}", { err = err }))
	end
	local shown_path = collapse_home(path, home)
	local session_note = include_session and (" (includes the last %d messages)"):format(MAX_MESSAGES) or ""
	local session_note_ui = include_session and T(" (includes the last {n} messages)", { n = MAX_MESSAGES }) or ""
	local receipt = ("Report saved to %s%s — check it before sharing, then attach it to a bug report: %s"):format(
		shown_path,
		session_note,
		BUG_REPORT_URL
	)
	if ui.connected and ui.connected() then
		local toast = T(
			"Report saved to {path}{note} — check it before sharing. Bug report form link is at the top of the file.",
			{ path = shown_path, note = session_note_ui }
		)
		ui.notify(toast, "success")
	end
	return receipt
end
