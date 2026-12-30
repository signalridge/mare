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

function M.translate_login_line(T, text)
	if type(text) ~= "string" then
		return tostring(text or "")
	end
	local p = text:match("^([^:]+): no key needed$")
	if p then
		return T("{provider}: no key needed", { provider = p })
	end
	local p2, hint = text:match("^([^:]+): not logged in — (.+)$")
	if p2 then
		return T("{provider}: not logged in — {hint}", { provider = p2, hint = hint })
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
	local wp, wothers, wsrc, wrule = text:match("^  ⚠ ([^ ]+) also has (.-) — not used while (.-) is set %((.+)%)$")
	if wp then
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
	}
	return map[name] or name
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
	return detail
end

return M
