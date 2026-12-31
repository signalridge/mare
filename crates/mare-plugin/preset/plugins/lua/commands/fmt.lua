-- commands.fmt: display-width alignment, English passthrough for non-interactive runs,
-- and UI-only translation helpers shared by /status, /doctor and /config.
local T = mare.i18n.bind("commands")

local M = {}

function M.en_t(text, vars)
	if not vars then
		return text
	end
	return (
		string.gsub(text, "{(%w+)}", function(name)
			local v = vars[name]
			return v ~= nil and tostring(v) or ("{" .. name .. "}")
		end)
	)
end

function M.translator(connected)
	return connected and T or M.en_t
end

--- Pad `s` on the right with spaces to display width `col_w`, keeping at least `min_gap` spaces.
function M.pad_col(s, col_w, min_gap)
	local text = tostring(s or "")
	local w = mare.text.width(text)
	return text .. string.rep(" ", math.max(min_gap or 1, col_w - w))
end

local function k(n)
	return n >= 1000 and ("%.1fk"):format(n / 1000) or tostring(n)
end

function M.cost_text(T, t, fmt)
	fmt = fmt or "$%.4f"
	local subscription = t.subscription_requests or 0
	if subscription > 0 and t.requests == subscription then
		return T("subscription, not billed")
	end
	local s = (t.cost_unknown and t.cost == 0) and T("unknown") or fmt:format(t.cost or 0)
	if t.cost_unknown and (t.cost or 0) > 0 then
		s = s .. T(" (incomplete)")
	end
	if subscription > 0 then
		if subscription == 1 then
			s = s .. T(" (+{n} subscription request, not billed)", { n = subscription })
		else
			s = s .. T(" (+{n} subscription requests, not billed)", { n = subscription })
		end
	end
	return s
end

function M.descendants_text(T, d)
	local runs = d.runs == 1 and T("{n} run", { n = d.runs }) or T("{n} runs", { n = d.runs })
	local reqs = d.requests == 1 and T("{n} request", { n = d.requests }) or T("{n} requests", { n = d.requests })
	local toks =
		T("{n} tokens", { n = k((d.input or 0) + (d.output or 0) + (d.cache_read or 0) + (d.cache_write or 0)) })
	return T("{runs} · {reqs} · {toks} · {cost}", {
		runs = runs,
		reqs = reqs,
		toks = toks,
		cost = M.cost_text(T, d),
	})
end

local function window_name(T, mins)
	if not mins then
		return T("window")
	end
	if mins >= 7 * 24 * 60 - 60 then
		return T("weekly")
	end
	if mins >= 24 * 60 then
		return T("{n}d", { n = math.floor(mins / 1440 + 0.5) })
	end
	return T("{n}h", { n = math.max(1, math.floor(mins / 60 + 0.5)) })
end

local function reset_text(T, reset_at_ms)
	if not reset_at_ms then
		return ""
	end
	local left = (reset_at_ms - mare.task.now()) / 1000
	if left <= 0 then
		return T(" · resets now")
	end
	if left < 3600 then
		return T(" · resets in {m}m", { m = math.ceil(left / 60) })
	end
	if left < 48 * 3600 then
		return T(" · resets in {h}h {m}m", { h = math.floor(left / 3600), m = math.floor(left % 3600 / 60) })
	end
	return T(" · resets in {d}d", { d = math.floor(left / 86400 + 0.5) })
end

function M.quota_lines(T, limits)
	local out = {}
	local names = {}
	for p in pairs(limits or {}) do
		names[#names + 1] = p
	end
	table.sort(names)
	for _, p in ipairs(names) do
		local l = limits[p]
		for _, key in ipairs({ "primary", "secondary" }) do
			local w = l[key]
			if w and w.used_percent then
				local used = math.floor(w.used_percent + 0.5)
				out[#out + 1] = {
					text = T("{provider} {window}: {used}% used, {left}% left{reset}", {
						provider = p,
						window = window_name(T, w.window_minutes),
						used = used,
						left = math.max(0, 100 - used),
						reset = reset_text(T, w.reset_at_ms),
					}),
					warning = w.used_percent >= 90,
					gauge = w.used_percent / 100,
				}
			end
		end
		if l.reached then
			out[#out + 1] = {
				text = T("{provider}: limit reached ({reason})", { provider = p, reason = tostring(l.reached) }),
				warning = true,
			}
		end
		if l.credits then
			out[#out + 1] = {
				text = T("{provider} credits: {credits}", { provider = p, credits = tostring(l.credits) }),
			}
		end
	end
	return out
end

local function translate_override_body(T, body)
	local wp, wothers, wsrc, wrule = body:match("^([^ ]+) also has (.-) — not used while (.-) is set %((.+)%)$")
	if not wp then
		return nil
	end
	local rule = wrule
	if wrule == "init.lua wins" then
		rule = T("init.lua wins")
	else
		local rp = wrule:match("^stored logins win; /logout (.+) to use it$")
		if rp then
			rule = T("stored logins win; /logout {provider} to use it", { provider = rp })
		end
	end
	local src = wsrc == "the first" and T("the first") or wsrc
	return T("  ⚠ {provider} also has {others} — not used while {source} is set ({rule})", {
		provider = wp,
		others = wothers,
		source = src,
		rule = rule,
	})
end

local function translate_login_hint(T, hint)
	local cmd, envs = hint:match("^run (.+) or set (.+)$")
	if cmd and envs then
		return T("run {cmd} or set {envs}", { cmd = cmd, envs = envs })
	end
	local only_cmd = hint:match("^run (/login %S+)$") or hint:match("^run (`mare login %S+`)$")
	if only_cmd then
		return T("run {cmd}", { cmd = only_cmd })
	end
	return hint
end

function M.translate_login_line(T, text)
	if type(text) ~= "string" then
		return tostring(text or "")
	end
	local p = text:match("^([^:]+): no key needed$")
	if p then
		return T("{provider}: no key needed", { provider = p })
	end
	local pc = text:match("^([^:]+): configured$")
	if pc then
		return T("{provider}: configured", { provider = pc })
	end
	local p2, hint = text:match("^([^:]+): not logged in — (.+)$")
	if p2 then
		return T("{provider}: not logged in — {hint}", { provider = p2, hint = translate_login_hint(T, hint) })
	end
	local p3, method, bits = text:match("^([^:]+): ([^%(]+) %((.+)%)$")
	if p3 and method then
		bits = bits:gsub("expires (%d%d%d%d%-%d%d%-%d%d %d%d:%d%d)", function(dt)
			return T("expires {date}", { date = dt })
		end)
		bits = bits:gsub("expired %(refreshed on the next request%)", function()
			return T("expired (refreshed on the next request)")
		end)
		return T("{provider}: {method} ({details})", { provider = p3, method = method, details = bits })
	end
	local ov_body = text:match("^  ⚠ (.+)$")
	if ov_body then
		local translated = translate_override_body(T, ov_body)
		if translated then
			return translated
		end
	end
	return text
end

function M.translate_doctor_name(T, name)
	local map = {
		version = T("version"),
		model = T("model"),
		plugins = T("plugins"),
		declaration = T("declaration"),
		config = T("config"),
		["unbound keymap actions"] = T("unbound keymap actions"),
		terminal = T("terminal"),
		["plugin checks"] = T("plugin checks"),
		["model sources"] = T("model sources"),
		["model params"] = T("model params"),
		["credential sources"] = T("credential sources"),
		["credential overrides"] = T("credential overrides"),
		skills = T("skills"),
		["subagent skills"] = T("subagent skills"),
		["system prompt"] = T("system prompt"),
		["compact stages"] = T("compact stages"),
		["compaction summary prompt"] = T("compaction summary prompt"),
		["sandbox writable"] = T("sandbox writable"),
		["web search backends"] = T("web search backends"),
		["web fetch backends"] = T("web fetch backends"),
		["package lock"] = T("package lock"),
		["package dependencies"] = T("package dependencies"),
		["package dependency cycles"] = T("package dependency cycles"),
		packages = T("packages"),
		["plugin selection"] = T("plugin selection"),
		["plugin names"] = T("plugin names"),
		git = T("git"),
		["git ssh"] = T("git ssh"),
		["mcp config"] = T("mcp config"),
		["theme config"] = T("theme config"),
		["opencode Go routes"] = T("opencode Go routes"),
	}
	if map[name] then
		return map[name]
	end
	local reach = type(name) == "string" and name:match("^reach (.+)$")
	if reach then
		return T("reach {provider}", { provider = reach })
	end
	local pd = type(name) == "string" and name:match("^provider directory %((.+)%)$")
	if pd then
		return T("provider directory ({name})", { name = pd })
	end
	return name
end

local function translate_web_flag(T, flag)
	if flag == "available" then
		return T("available")
	elseif flag == "unavailable" then
		return T("unavailable")
	elseif flag == "selected" then
		return T("selected")
	elseif flag == "unconfined" then
		return T("unconfined")
	end
	return flag
end

local function translate_web_backends(T, detail)
	if detail == "none" then
		return T("none")
	end
	return (
		detail:gsub("([^,%s]+) %(([^)]+)%)", function(id, flags)
			local out = {}
			for flag in flags:gmatch("[^,]+") do
				local trimmed = flag:match("^%s*(.-)%s*$")
				out[#out + 1] = translate_web_flag(T, trimmed)
			end
			return id .. " (" .. table.concat(out, ", ") .. ")"
		end)
	)
end

function M.translate_doctor_detail(T, name, detail)
	if type(detail) ~= "string" then
		return tostring(detail or "")
	end
	if name == "model" and detail == "none — /login, then /model" then
		return T("none — /login, then /model")
	end
	if name == "plugins" then
		local n = detail:match("^(%d+) loaded$")
		if n then
			return T("{n} loaded", { n = n })
		end
		if detail == "not chosen yet (/plugins → Discover)" then
			return T("not chosen yet (/plugins → Discover)")
		end
	end
	if name == "config" and detail == "no warnings" then
		return T("no warnings")
	end
	if name == "unbound keymap actions" then
		local parts = detail:match("^no key bound for (.+) %(Ctrl%+C still cancels modals%)$")
		if parts then
			return T("no key bound for {actions} (Ctrl+C still cancels modals)", { actions = parts })
		end
	end
	if name == "terminal" then
		local term, mux, kp, color, imgs =
			detail:match("^(.-)( in .-) · keyboard protocol (.-) · (.-) · images (.+)$")
		if not term then
			term, kp, color, imgs = detail:match("^(.-) · keyboard protocol (.-) · (.-) · images (.+)$")
			mux = nil
		end
		if term and kp and color and imgs then
			local kp_t = kp == "on" and T("on") or T("off (/terminal-setup)")
			local color_t = color == "no color" and T("no color")
				or color == "true color" and T("true color")
				or color:gsub("^(%S+) color$", function(d)
					return T("{depth} color", { depth = d })
				end)
			local imgs_t = imgs == "none" and T("none") or imgs
			if mux then
				local mn = mux:sub(5)
				return T("{term} in {mux} · keyboard protocol {kp} · {color} · images {images}", {
					term = term,
					mux = mn,
					kp = kp_t,
					color = color_t,
					images = imgs_t,
				})
			end
			return T("{term} · keyboard protocol {kp} · {color} · images {images}", {
				term = term,
				kp = kp_t,
				color = color_t,
				images = imgs_t,
			})
		end
	end
	if name == "model params" then
		if detail == "none" then
			return T("none")
		end
		local out = detail:gsub(" · sub%-agents run without: ([^·]+)$", function(list)
			return T(" · sub-agents run without: {list}", { list = list })
		end)
		if out:sub(1, 7) == "none · " then
			out = T("none") .. out:sub(5)
		end
		return out
	end
	if name == "credential sources" then
		if detail == "none — run /login or set a provider's API key variable" then
			return T("none — run /login or set a provider's API key variable")
		end
		local parts = {}
		for part in (detail .. "; "):gmatch("(.-); ") do
			if part == "none — run /login or set a provider's API key variable" then
				parts[#parts + 1] = T("none — run /login or set a provider's API key variable")
			else
				local prov = part:match("^([^:]+): none$")
				parts[#parts + 1] = prov and T("{provider}: none", { provider = prov }) or part
			end
		end
		return table.concat(parts, "; ")
	end
	if name == "credential overrides" then
		local parts = {}
		for part in (detail .. "; "):gmatch("(.-); ") do
			local ov = translate_override_body(T, part)
			parts[#parts + 1] = ov and (ov:gsub("^  ⚠ ", "")) or part
		end
		return table.concat(parts, "; ")
	end
	if type(name) == "string" and name:sub(1, 6) == "reach " then
		local url, status = detail:match("^(%S+) reachable %(HTTP (%d+)%)$")
		if url and status then
			return T("{url} reachable (HTTP {status})", { url = url, status = status })
		end
		return detail
	end
	if name == "skills" then
		local loaded, skipped, warns, rest = detail:match("^(%d+) loaded, (%d+) skipped, (%d+) warning%(s%)(.*)$")
		if loaded then
			return T("{loaded} loaded, {skipped} skipped, {warnings} warning(s)", {
				loaded = loaded,
				skipped = skipped,
				warnings = warns,
			}) .. rest
		end
	end
	if name == "subagent skills" then
		local list = detail:match("^not in loaded skills: (.+)$")
		if list then
			return T("not in loaded skills: {list}", { list = list })
		end
	end
	if name == "compaction summary prompt" then
		local src = detail:match("^replaced by (.+)$")
		if src then
			return T("replaced by {source}", { source = src })
		end
	end
	if name == "sandbox writable" then
		local dirs = detail:match(
			"^configured writable directories don't exist and are skipped %(not writable in the sandbox%): (.+)$"
		)
		if dirs then
			return T(
				"configured writable directories don't exist and are skipped (not writable in the sandbox): {dirs}",
				{
					dirs = dirs,
				}
			)
		end
	end
	if name == "web search backends" or name == "web fetch backends" then
		return translate_web_backends(T, detail)
	end
	if name == "package lock" then
		if detail == "none yet (created by the first sync)" then
			return T("none yet (created by the first sync)")
		end
		local path, count = detail:match("^(.+) %((%d+) packages%)$")
		if path and count then
			return T("{path} ({n} packages)", { path = path, n = count })
		end
		return detail
	end
	if name == "package dependencies" then
		if detail == "all declared dependencies present, no cycles" then
			return T("all declared dependencies present, no cycles")
		end
		local missing = detail:match("^missing: (.+)$")
		if missing then
			return T("missing: {detail}", { detail = missing })
		end
	end
	if name == "plugin names" then
		if detail == "no duplicate names" then
			return T("no duplicate names")
		end
		local clashes = detail:match("^defined twice in one place %(neither is loaded%): (.+)$")
		if clashes then
			return T("defined twice in one place (neither is loaded): {detail}", { detail = clashes })
		end
		local overrides = detail:match("^overrides: (.+)$")
		if overrides then
			return T("overrides: {detail}", { detail = overrides })
		end
	end
	if name == "git" then
		local ver = detail:match("^(.-) — packages need git 2%.19 or newer$")
		if ver then
			return T("{version} — packages need git 2.19 or newer", { version = ver })
		end
		local err = detail:match("^not usable %((.+)%): packages can't be installed$")
		if err then
			return T("not usable ({err}): packages can't be installed", { err = err })
		end
	end
	if name == "opencode Go routes" then
		return (detail:gsub(", unavailable%)", ", " .. T("unavailable") .. ")"))
	end
	if type(name) == "string" and name:sub(1, 4) == "mcp " and name ~= "mcp config" then
		local tier, st, tools = detail:match("^([^,]+), ([^,]+), (%d+) tools$")
		if tier and st and tools then
			return T("{tier}, {state}, {tools}", {
				tier = tier,
				state = st,
				tools = tonumber(tools) == 1 and T("{n} tool", { n = tools }) or T("{n} tools", { n = tools }),
			})
		end
		local tier2, st2 = detail:match("^([^,]+), ([^,]+), not connected$")
		if tier2 and st2 then
			return T("{tier}, {state}, not connected", { tier = tier2, state = st2 })
		end
	end
	return detail
end

return M
