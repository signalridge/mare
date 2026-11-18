-- statusline.bars: left/right/peer-allow/cost/quota status bar renderers and events;
-- part of the `statusline` plugin (plugins/statusline.lua).
local compact_threshold = require("statusline.compact")

local M = {}

local MODE_STYLE = {
	["read-only"] = "MareModeReadOnly",
	auto = "MareModeAuto",
	["full-access"] = "MareModeFull",
	custom = "MareModeCustom",
}
local MODE_TEXT = { ["read-only"] = "READ", auto = "AUTO", ["full-access"] = "FULL", custom = "CUSTOM" }

local function fmt_k(n)
	if n >= 1e6 then
		return ("%.1fM"):format(n / 1e6)
	end
	if n >= 1000 then
		return ("%dk"):format(math.floor(n / 1000))
	end
	return tostring(n)
end

local function mcp_connecting(ctx)
	local mcp = ctx:get("mcp")
	if not (mcp and mcp.list_servers) then
		return 0
	end
	local ok, st = pcall(mcp.list_servers, mcp)
	local n = 0
	for _, sv in ipairs(ok and st and st.data or {}) do
		if sv.state == "connecting" then
			n = n + 1
		end
	end
	return n
end

local function window_label(w)
	local m = w.window_minutes
	if not m then
		return nil
	end
	if m >= 7 * 24 * 60 - 60 then
		return "wk"
	end
	if m >= 24 * 60 then
		return ("%dd"):format(math.floor(m / 1440 + 0.5))
	end
	return ("%dh"):format(math.max(1, math.floor(m / 60 + 0.5)))
end

local function quota_text(limits)
	if not limits then
		return nil
	end
	local parts = {}
	for _, key in ipairs({ "primary", "secondary" }) do
		local w = limits[key]
		if w and w.used_percent then
			local left = math.max(0, 100 - w.used_percent)
			local label = window_label(w)
			parts[#parts + 1] = ("%s%d%%"):format(label and (label .. " ") or "", math.floor(left + 0.5))
		end
	end
	if #parts == 0 then
		return nil
	end
	local low = false
	for _, key in ipairs({ "primary", "secondary" }) do
		local w = limits[key]
		if w and w.used_percent and w.used_percent >= 90 then
			low = true
		end
	end
	return table.concat(parts, " · ") .. " left", low
end

local function peer_allow()
	local p = (mare.o and mare.o.peer) or (mare.config and mare.config.peer) or nil
	local a = type(p) == "table" and p.allow or nil
	return type(a) == "table" and #a > 0 and a or nil
end

local function count_keys(t)
	local n = 0
	for _ in pairs(t) do
		n = n + 1
	end
	return n
end

local function setup_left(ctx, S)
	ctx.ui:status("left", {
		align = "left",
		order = 0,
		render = function()
			local segs = {}
			if S.mode and S.shown("mode") then
				segs[#segs + 1] = S.partial and { text = "PARTIAL", style = "MareModeCustom" }
					or {
						text = ctx:get("permissions") and (MODE_TEXT[S.mode] or string.upper(S.mode))
							or "PERMISSIONS OFF",
						style = MODE_STYLE[S.mode] or "MareModeCustom",
					}
			end
			if S.ephemeral then
				segs[#segs + 1] = { text = "ephemeral", style = "MareWarning" }
			end
			if S.readonly_view then
				segs[#segs + 1] = { text = "read-only", style = "MareWarning" }
			end
			local connecting = mcp_connecting(ctx)
			if connecting > 0 then
				segs[#segs + 1] = { text = "MCP connecting " .. connecting, style = "MareStatus" }
			end
			local failed = mare.plugins.failures()
			if #failed > 0 then
				local text = #failed > 1 and (#failed .. " startup errors")
					or failed[1].kind == "config" and "config error"
					or ("plugin " .. failed[1].plugin .. " failed")
				segs[#segs + 1] = { text = text .. " · /reload", style = "MareWarning" }
			end
			if S.workflow then
				segs[#segs + 1] = { text = ui.icon("workflow") .. " workflow", style = "MareAccent" }
			end
			local n = count_keys(S.jobs_running)
			if n > 0 then
				segs[#segs + 1] = { text = ui.icon("jobs") .. " " .. n, style = "MareStatus" }
			end
			if #segs == 0 then
				return nil
			end
			return ui.Line(ui.Segments(segs, "left"))
		end,
	})
end

local function setup_right(ctx, cfg, S)
	ctx.ui:status("right", {
		align = "right",
		order = 0,
		render = function()
			local segs = {}
			local m = ctx.llm:current()
			if not m then
				segs[#segs + 1] = { text = "no model · /login", style = "MareWarning" }
			else
				local e = S.shown("effort") and ctx.llm:effort() or nil
				local text = S.shown("model") and (m.name or m.id) or ""
				text = text .. ((m.reasoning and e) and ((text ~= "" and " " or "") .. e) or "")
				if text ~= "" then
					segs[#segs + 1] = { text = text, style = "MareMuted" }
				end
				local usage_service = ctx:get("usage")
				local used = usage_service and usage_service:context_tokens() or 0
				if m.context_window and used > 0 and S.shown("context") then
					local frac = used / m.context_window
					local pct = math.floor(frac * 100 + 0.5)
					local color = pct >= 85 and "MareError" or (pct >= 65 and "MareWarning" or "MareStatusDim")
					local gtext = ("%s %s/%s %d%%"):format(
						ui.Gauge(frac, cfg.gauge_width),
						fmt_k(used),
						fmt_k(m.context_window),
						pct
					)
					local limit = compact_threshold(ctx:get("compact"), m)
					if limit and used > limit * 0.9 then
						gtext = gtext .. " · compacts soon"
						color = "MareWarning"
					end
					segs[#segs + 1] = { text = gtext, style = color }
				end
			end
			if ui.width() >= cfg.cwd_min_terminal_width and S.shown("cwd") then
				segs[#segs + 1] = { text = ui.display_path(mare.cwd, cfg.cwd_width), style = "MareDim" }
			end
			if S.branch and S.shown("branch") then
				segs[#segs + 1] = { text = ui.icon("branch") .. " " .. S.branch, style = "MareDim" }
			end
			local extra = {}
			if S.pr and S.pr_branch == S.branch and S.shown("pr") then
				extra[#extra + 1] = ui.Span(ui.icon("pr") .. " #" .. tostring(S.pr.number)):hl("MareDim"):link(S.pr.url)
			end
			if S.changed and S.changed > 0 and S.shown("changes") then
				extra[#extra + 1] = ui.Span(ui.icon("changes") .. " " .. S.changed):hl("MareDim")
			end
			if #segs == 0 and #extra == 0 then
				return nil
			end
			local line = #segs > 0 and ui.Line(ui.Segments(segs, "right")) or ui.Line({})
			for i, sp in ipairs(extra) do
				if #segs > 0 or i > 1 then
					table.insert(line.spans, ui.Span(" · "):hl("MareSubtle"))
				end
				table.insert(line.spans, sp)
			end
			return line
		end,
	})
end

local function setup_aux_bars(ctx, S)
	ctx.ui:status("peer-allow", {
		align = "right",
		order = 15,
		render = function()
			local a = peer_allow()
			if not a then
				return nil
			end
			return ui.Line({ ui.Span("peer: " .. table.concat(a, ",")):hl("MareWarning") })
		end,
	})
	ctx.ui:status("cost", {
		align = "right",
		order = 10,
		render = function()
			local usage_service = ctx:get("usage")
			local t = usage_service and usage_service:totals()
			if not t or t.cost <= 0 or not S.shown("cost") then
				return nil
			end
			return ui.Line({ ui.Span(("$%.2f"):format(t.cost)):hl("MareDim") })
		end,
	})
	ctx.ui:status("quota", {
		align = "right",
		order = 5,
		render = function()
			local text, low = quota_text(S.limits)
			if not text or not S.shown("quota") then
				return nil
			end
			return ui.Line({ ui.Span(text):hl(low and "MareWarning" or "MareDim") })
		end,
	})
end

local function setup_events(ctx, S)
	ctx:on("session/changed", function()
		local session_service = ctx:get("session")
		local info = session_service and session_service:info() or {}
		S.readonly_view = info.readonly == true
	end)
	for _, ev in ipairs({ "mcp/changed", "mcp/ready", "mcp/error", "tools/loaded", "reload/done" }) do
		ctx:on(ev, function()
			ctx.ui:invalidate("left")
		end)
	end
	ctx:on("permission/changed", function(ev)
		S.mode = type(ev) == "table" and (ev.preset or ev.mode) or ev
		S.partial = type(ev) == "table" and ev.partial == true
		local permissions = ctx:get("permissions")
		if permissions and permissions.is_partial then
			local ok, current = pcall(function()
				return permissions:is_partial()
			end)
			if ok then
				S.partial = current == true
			end
		end
		ctx.ui:invalidate("left")
	end)
	-- checked when the app is ready: on the cordis tree the optional permissions service may
	-- start after this plugin
	ctx:on("app/ready", function()
		if ctx:get("permissions") then
			return
		end
		do
			local policy = mare.proc.sandbox.current()
			local WARN = policy
					and ("Built-in permissions service is off: sandbox %s is active; built-in approvals are unavailable. Other policy hooks may apply."):format(
						tostring(policy.level or "custom")
					)
				or "Built-in permissions service is off: no session sandbox is set and built-in approvals are unavailable. Other policy hooks may apply."
			if ui.connected() then
				ui.notify(WARN, "error")
			else
				io.stderr:write("mare: warning: " .. WARN .. "\n")
			end
		end
	end)
	ctx:on("workflow/changed", function(ev)
		S.workflow = type(ev) == "table" and ev.enabled == true
		ctx.ui:invalidate("left")
	end)
	ctx:on("jobs/changed", function(ev)
		local j = ev and ev.job
		if j and j.id then
			S.jobs_running[j.id] = j.status == "running" and true or nil
			ctx.ui:invalidate("left")
		end
	end)
	ctx:on("option/changed", function(ev)
		if type(ev) == "table" and ev.name == "peer" then
			ctx.ui:invalidate("peer-allow")
		end
	end)
	ctx:on("llm/rate-limits", function(ev)
		S.limits = ev and ev.limits
		ctx.ui:invalidate("quota")
		ctx.ui:invalidate("right")
	end)
end

function M.setup(ctx, cfg, S)
	setup_left(ctx, S)
	setup_right(ctx, cfg, S)
	setup_aux_bars(ctx, S)
	setup_events(ctx, S)
	return {
		fmt_k = fmt_k,
		MODE_TEXT = MODE_TEXT,
		MODE_STYLE = MODE_STYLE,
		mcp_connecting = function()
			return mcp_connecting(ctx)
		end,
		quota_text = function()
			return quota_text(S.limits)
		end,
		count_jobs = function()
			return count_keys(S.jobs_running)
		end,
	}
end

return M
