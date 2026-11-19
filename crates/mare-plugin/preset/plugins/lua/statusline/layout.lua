-- statusline.layout: the look-driven status bar (`mare.plugin("statusline", { layout = … })`,
-- statusline.looks). Builds the segments of both sides, then fits them to the terminal width
-- by walking the look's `drop` list (an id drops that segment, `id:short` swaps in its short
-- form), like Codex's footer collapse (footer.rs:352-520) and jcode's compaction ladder
-- (ui_input.rs:1320-1333). What still doesn't fit is cut by the core.
local M = {}

local function width(pieces)
	local w = 0
	for _, p in ipairs(pieces) do
		w = w + mare.text.width(p[1])
	end
	return w
end

--- side: ordered { id, seg } → pieces joined by the look's separator
local function join(side, L, state)
	local out = {}
	for _, it in ipairs(side) do
		local s = state[it.id]
		if s ~= "drop" then
			local pieces = (s == "short" and it.seg.short) or it.seg.full
			if #out > 0 then
				out[#out + 1] = L.sep == "space" and { "  ", nil } or { " · ", "MareSubtle" }
			end
			for _, p in ipairs(pieces) do
				out[#out + 1] = p
			end
		end
	end
	return out
end

--- fit(left, right, L, room) -> left pieces, right pieces
function M.fit(left, right, L, room)
	local state = {}
	local l, r = join(left, L, state), join(right, L, state)
	for _, step in ipairs(L.drop or {}) do
		-- the core puts two cells before the left side and at least one between the sides
		if width(l) + width(r) + 3 <= room then
			break
		end
		local id = string.match(step, "^([%w_]+):short$")
		if id then
			state[id] = "short"
		else
			id = string.match(step, "^[%w_]+$")
			state[id or ""] = "drop"
		end
		if id then
			l, r = join(left, L, state), join(right, L, state)
		end
	end
	return l, r
end

--- pieces → a Line (a piece: { text, style name, bold?, fg colour? })
function M.line(pieces)
	local ui = mare.ui
	local spans = {}
	for _, p in ipairs(pieces) do
		local sp = ui.Span(p[1])
		if p[2] then
			sp = sp:hl(p[2])
		end
		if p[3] then
			sp = sp:bold()
		end
		if p[4] then
			sp = sp:fg(p[4])
		end
		spans[#spans + 1] = sp
	end
	return ui.Line(spans)
end

--- install(ctx, cfg, P, L): registers the bar's two sides in place of the classic ones
function M.install(ctx, cfg, P, L)
	local ui = mare.ui
	-- what the hint row depends on: a turn running, queued messages, sub-agents
	local act = { running = false, queued = 0, agents = 0 }
	local children = {}
	P.activity = function()
		return act
	end
	local function redraw()
		ctx.ui:invalidate("left")
		ctx.ui:invalidate("right")
	end
	ctx:on("turn/started", function()
		act.running = true
		redraw()
	end)
	ctx:on("turn/completed", function()
		act.running, act.queued = false, 0
		redraw()
	end)
	ctx:on("queue/changed", function(ev)
		act.queued = type(ev) == "table" and (#(ev.steer or {}) + #(ev.follow or {})) or 0
		redraw()
	end)
	for ev, d in pairs({ ["subagent/started"] = true, ["subagent/completed"] = false }) do
		ctx:on(ev, function(e)
			if type(e) == "table" and e.id then
				children[e.id] = d or nil
				local n = 0
				for _ in pairs(children) do
					n = n + 1
				end
				act.agents = n
				redraw()
			end
		end)
	end
	-- a change shown briefly on the left (mare's own; Kimi's transient hint footer.ts:249-257)
	local flash, flash_gen = nil, 0
	P.flash = function()
		return flash
	end
	local function show(text)
		if (L.flash or 0) <= 0 then
			return
		end
		flash_gen = flash_gen + 1
		local gen = flash_gen
		flash = text
		redraw()
		ctx:spawn(function()
			mare.task.sleep(L.flash * 1000)
			if gen == flash_gen then
				flash = nil
				redraw()
			end
		end)
	end
	local function now_model()
		local m = ctx.llm:current()
		return m and (m.name or m.id) or nil, m and m.reasoning and ctx.llm:effort() or nil
	end
	local last_model, last_effort = now_model()
	ctx:on("llm/model-changed", function()
		local m, e = now_model()
		if m ~= last_model and m then
			show("model → " .. m)
		elseif e ~= last_effort and e then
			show("effort → " .. e)
		end
		last_model, last_effort = m, e
	end)
	ctx:on("mcp/ready", function(ev)
		local name = type(ev) == "table" and (ev.name or ev.server) or nil
		show("MCP " .. (name and (name .. " ") or "") .. "ready")
	end)
	local S = require("statusline.segments")(ctx, P, L)
	local function build()
		local function side(ids)
			local out = {}
			for _, id in ipairs(ids or {}) do
				local f = S[id]
				local seg = f and f()
				if seg and seg.full and #seg.full > 0 then
					out[#out + 1] = { id = id, seg = seg }
				end
			end
			return out
		end
		local room = (ui.width and ui.width() or 80) - (cfg.layout_margin or 2)
		return M.fit(side(L.left), side(L.right), L, room)
	end
	-- each side fits both (the drop order spans the two sides); a side renders only when
	-- invalidated, so the double build is cheap
	local function both(which)
		local l, r = build()
		local p = which == "left" and l or r
		return #p > 0 and M.line(p) or nil
	end
	ctx.ui:status("left", {
		align = "left",
		order = 0,
		render = function()
			return both("left")
		end,
	})
	ctx.ui:status("right", {
		align = "right",
		order = 0,
		render = function()
			return both("right")
		end,
	})
	-- folded into the sides
	for _, id in ipairs({ "cost", "quota" }) do
		ctx.ui:status(id, { render = function() end })
	end
end

return M
