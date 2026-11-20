-- ui.working: the working line's look from `mare.o.working_indicator` (part of the `ui`
-- plugin). The looks are data (ui.working_looks, exposed as mare.ui.Working.looks / .frames /
-- .sweeps); ui.working_draw turns one into nodes; the core only animates them (ui.Frames).
-- The default, "spinner", installs nothing: the core draws today's line.
--
-- Labels per phase can be renamed too:
--   mare.o.working_indicator = { preset = "combined",
--     verbs = { thinking = "Thinking", responding = "Responding", tool = "Working", shell = "Running bash", exploring = "Exploring" } }
local M = {}
local data = require("ui.working_looks")
local draw = require("ui.working_draw")

local KEYS = { "glyph", "label", "time", "elapsed", "tokens", "esc", "sep", "tail", "tools", "interval_ms" }

local function value(v)
	if v == "on" or v == "true" then
		return true
	elseif v == "off" or v == "false" then
		return false
	end
	return v
end

local function closest(needle, map)
	if type(needle) ~= "string" then
		return nil
	end
	local best, best_d
	local n = #needle
	for k in pairs(map) do
		local m = #k
		local prev, cur = {}, {}
		for j = 0, m do
			prev[j] = j
		end
		for i = 1, n do
			cur[0] = i
			local ai = needle:byte(i)
			for j = 1, m do
				local cost = ai == k:byte(j) and 0 or 1
				cur[j] = math.min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + cost)
			end
			prev, cur = cur, prev
		end
		local d = prev[m]
		if d <= math.max(2, math.floor(n / 2)) and (not best_d or d < best_d) then
			best, best_d = k, d
		end
	end
	return best
end

--- the look for an option value (`ui.working`, with optional `working_indicator` override)
function M.resolve(o)
	local v = o and o.working_indicator
	if v == nil then
		v = o and type(o.ui) == "table" and o.ui.working or nil
	end
	local preset, over = "combined", {}
	if type(v) == "string" then
		local first = true
		for raw in string.gmatch(v, "[^,]+") do
			local part = string.match(raw, "^%s*(.-)%s*$")
			if first then
				preset, first = part ~= "" and part or preset, false
			else
				local k, x = string.match(part, "^(%w+)=(.+)$")
				if k then
					over[k] = value(x)
				end
			end
		end
	elseif type(v) == "table" then
		preset = v.preset or "combined"
		if v.preset == nil and v.glyph == nil then
			over.glyph = "swell"
		end
		for _, k in ipairs(KEYS) do
			if v[k] ~= nil then
				over[k] = value(v[k])
			end
		end
		over.frames = v.frames
	else
		over.glyph = "swell"
	end
	local base = data.looks[preset]
	if not base then
		local near = closest(preset, data.looks)
		mare.log(
			"warn",
			("unknown working preset `%s`%s"):format(
				tostring(preset),
				near and (" — did you mean `" .. near .. "`?") or ""
			)
		)
		base = data.looks.combined
	end
	local out = {}
	for k, x in pairs(base) do
		out[k] = x
	end
	for k, x in pairs(over) do
		out[k] = x
	end
	if out.elapsed and not over.time then
		out.time = out.elapsed
	end
	if
		out.glyph
		and out.glyph ~= "none"
		and out.glyph ~= "bullet"
		and out.glyph ~= "pulse"
		and not data.frames[out.glyph]
	then
		local near = closest(out.glyph, data.frames)
		mare.log(
			"warn",
			("unknown working glyph `%s`%s"):format(
				tostring(out.glyph),
				near and (" — did you mean `" .. near .. "`?") or ""
			)
		)
		out.glyph = "swell"
	end
	return out
end

--- install the look for `o` on mare.ui.Working (and whether tool rows hold still)
function M.apply(o)
	local U = mare.ui
	U.Working.looks, U.Working.frames, U.Working.sweeps = data.looks, data.frames, data.sweeps
	local L = M.resolve(o)
	U.ToolCall.still = L.tools == "still"
	U.Working.render = function(_, info)
		return draw.row(L, data, info)
	end
end

--- the label for a phase ("thinking" | "responding" | "tool" | "shell" | "exploring"): the
--- configured verb, else `default`
function M.verb(phase, default)
	local o = mare.o or mare.config or {}
	local w = o.working_indicator ~= nil and o.working_indicator or (type(o.ui) == "table" and o.ui.working)
	local v = type(w) == "table" and w.verbs
	local s = type(v) == "table" and v[phase]
	return type(s) == "string" and s ~= "" and s or default
end

return M
