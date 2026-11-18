-- First-open extras selection, using the same recommendations and sync as /pkg.
local M = {}
local extras_list = require("pkg.extras_list")
local categories = { "agent", "coding", "lang", "tools", "integration", "ui" }

local function record(result, tries)
	mare.state.update(function(state)
		state.onboarding = state.onboarding or {}
		state.onboarding.extras = { v = 1, result = result, tries = tries, at = os.time() }
	end)
end

--- Whether the first-open offer is due, the one check the offer and `mare doctor` share:
--- "due" (never answered, or the catalog was unavailable fewer than three times), "chosen" (an
--- extras.json exists: extras were chosen some other way), "answered", or nil when the state
--- cannot be read. The second result is the recorded step.
local function offer_status()
	local state = mare.state.read()
	if not state then
		return nil
	end
	local step = state.onboarding and state.onboarding.extras
	if step and (step.result ~= "unavailable" or (step.tries or 0) >= 3) then
		return "answered", step
	end
	if mare.fs.exists(mare.paths.config .. mare.fs.sep .. "extras.json") then
		return "chosen", step
	end
	return "due", step
end

--- The offer is still due (doctor's "extras: not chosen yet").
function M.due()
	return offer_status() == "due"
end

local function last_line(value)
	local last
	for line in tostring(value or ""):gmatch("[^\r\n]+") do
		if line:match("%S") then
			last = line
		end
	end
	return last
end

local function fetch_error(r)
	local ok, checks = pcall(mare.pkg.doctor)
	if ok then
		for _, check in ipairs(checks) do
			if check.name == "git" and not check.ok and tostring(check.detail):match("^not usable") then
				return "git is required"
			end
		end
	end
	local line = last_line((r.log or {})[#(r.log or {})]) or last_line(r.error) or "unknown error"
	return line:match(" failed: (.+)$") or line
end

local function questions(list)
	local enabled = {}
	for _, e in ipairs(list) do
		if e.enabled then
			enabled[e.name] = true
		end
	end
	local out = {}
	for _, category in ipairs(categories) do
		local recommended, other = {}, {}
		for _, e in ipairs(list) do
			if e.managed ~= false and e.category == category then
				local rec = e.recommended or extras_list.lua_recommends(e, enabled, list)
				local options = rec and recommended or other
				options[#options + 1] = { label = e.name, description = extras_list.detail(e), recommended = rec }
			end
		end
		for _, option in ipairs(other) do
			recommended[#recommended + 1] = option
		end
		if #recommended > 0 then
			out[#out + 1] = {
				id = category,
				header = category,
				question = "Choose " .. category .. " extras",
				multi_select = true,
				options = recommended,
			}
		end
	end
	return out
end

local function print_summary(summary, installed, log)
	local lines = {
		ui.Line({ ui.Span("Extras selection"):hl("MareTitle") }),
		ui.Line({ ui.Span("Enabled: " .. (#summary.enabled > 0 and table.concat(summary.enabled, ", ") or "none")) }),
		ui.Line({ ui.Span("Installed: " .. (#installed > 0 and table.concat(installed, ", ") or "none")) }),
		ui.Line({ ui.Span("Failed: " .. (#summary.failed > 0 and table.concat(summary.failed, ", ") or "none")) }),
	}
	for _, refused in ipairs(summary.refused) do
		lines[#lines + 1] = ui.Line({ ui.Span(refused.name .. ": " .. refused.reason) })
	end
	if #summary.failed > 0 then
		local tail = last_line(log)
		if tail then
			lines[#lines + 1] = ui.Line({ ui.Span(tail) })
		end
	end
	lines[#lines + 1] = ui.Line({ ui.Span("/pkg → Extras changes it later") })
	mare.ui.print(ui.Lines(lines))
end

--- Expand `names` over each extra's `extras` dependencies (matching mare-pkg's effective_extras).
local function expand_extras(names, by_name)
	local out, seen, queue = {}, {}, {}
	for _, name in ipairs(names) do
		queue[#queue + 1] = name
	end
	local i = 1
	while i <= #queue do
		local name = queue[i]
		i = i + 1
		if not seen[name] then
			seen[name] = true
			local e = by_name[name]
			if e then
				out[#out + 1] = e
				for _, dep in ipairs(e.extras or {}) do
					if not seen[dep] then
						queue[#queue + 1] = dep
					end
				end
			end
		end
	end
	return out
end

--- The packages the enabled extras (and their extra dependencies) need (only these are reported
--- as installed or failed: other packages init.lua declares are not this selection's).
local function wanted_packages(enabled, by_name)
	local wanted = {}
	for _, e in ipairs(expand_extras(enabled, by_name)) do
		for _, pkg_name in ipairs(e.required or {}) do
			wanted[pkg_name] = true
		end
	end
	return wanted
end

local function sync_summary(summary, sync, wanted)
	local installed = {}
	if not sync then
		return installed, ""
	end
	local log = table.concat(sync.log or {}, "\n") .. "\n" .. (sync.error or "")
	local status_ok, status = pcall(mare.pkg.status)
	if status_ok then
		for _, row in ipairs(status) do
			if wanted[row.name] or wanted[row.display] then
				if row.installed then
					installed[#installed + 1] = row.name
				elseif not row.disabled then
					summary.failed[#summary.failed + 1] = row.name
				end
			end
		end
	end
	if not sync.ok and #summary.failed == 0 then
		summary.failed[#summary.failed + 1] = sync.error or "sync failed"
	end
	return installed, log
end

function M.create(ctx, panel, run)
	--- choose() -> summary, or nil when the offer is not due (answered already, or an extras.json
	--- shows extras were chosen: recorded as chosen, nothing asked)
	return function()
		local status, previous = offer_status()
		if status == "chosen" then
			record("chosen", 0)
			return nil
		elseif status ~= "due" then
			return nil
		end
		local summary = { result = "skipped", enabled = {}, refused = {}, failed = {}, synced = false }
		local tries = previous and previous.tries or 0
		local answer = mare.ui.select({
			title = "Choose optional extras",
			items = {
				{ label = "Choose now", detail = "fetch the catalog from github.com/" .. mare.pkg.extras_repo },
				{ label = "Skip", detail = "choose later in /pkg → Extras" },
			},
		})
		summary.result = answer == 1 and "chosen" or "skipped"
		record(summary.result, tries) -- persist before fetching or installing
		if answer ~= 1 then
			return summary
		end

		local r = run("fetch_catalog", "Fetching the extras catalog")
		if not r.ok then
			summary.result = "unavailable"
			record(summary.result, tries + 1)
			mare.ui.notify("Extras catalog unavailable: " .. fetch_error(r), "warning")
			return summary
		end
		local list = mare.pkg.extras()
		local by_name = {}
		for _, e in ipairs(list) do
			by_name[e.name] = e
		end
		if #list > 30 then
			local enabled, sync = panel(2)
			if enabled then
				summary.enabled[1] = enabled
			end
			summary.synced = sync and sync.ok == true or false
			local installed, log = sync_summary(summary, sync, wanted_packages(summary.enabled, by_name))
			print_summary(summary, installed, log)
			return summary
		end
		local qs = questions(list)
		local answers = #qs > 0 and mare.ui.questions({ title = "Choose extras", questions = qs }) or nil
		if not answers or answers.dismissed then
			return summary
		end
		local selected = {}
		for _, category in ipairs(categories) do
			local a = answers.answers[category]
			for _, name in ipairs(a and a.selected or {}) do
				selected[#selected + 1] = by_name[name]
			end
		end
		if #selected == 0 then
			print_summary(summary, {}, "")
			return summary
		end
		local selected_names = {}
		for _, e in ipairs(selected) do
			selected_names[#selected_names + 1] = e.name
		end
		local body = { "Plugins run with your permissions and can read your files and run commands." }
		for _, e in ipairs(expand_extras(selected_names, by_name)) do
			body[#body + 1] = e.name .. " — " .. e.source
			for _, pkg_name in ipairs(e.required or {}) do
				body[#body + 1] = "  " .. pkg_name
			end
		end
		local confirm = mare.ui.select({
			title = "Install selected extras",
			body = body,
			items = { { label = "Install" }, { label = "Cancel" } },
		})
		if confirm ~= 1 then
			return summary
		end
		for _, e in ipairs(selected) do
			local accepted, err = mare.pkg.set_extra(e.name, true)
			if accepted then
				summary.enabled[#summary.enabled + 1] = e.name
				ctx.bus:emit("pkg/extra", { name = e.name, enabled = true })
			else
				summary.refused[#summary.refused + 1] = { name = e.name, reason = tostring(err) }
			end
		end
		local sync
		if #summary.enabled > 0 then
			sync = run("sync", nil, true)
		end
		summary.synced = sync and sync.ok == true or false
		local installed, log = sync_summary(summary, sync, wanted_packages(summary.enabled, by_name))
		print_summary(summary, installed, log)
		return summary
	end
end

return M
