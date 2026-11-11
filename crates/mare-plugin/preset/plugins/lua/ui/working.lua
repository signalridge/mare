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

local KEYS = { "glyph", "label", "time", "tokens", "esc", "sep", "tail", "tools" }

local function value(v)
	if v == "on" or v == "true" then
		return true
	elseif v == "off" or v == "false" then
		return false
	end
	return v
end

--- the look for an option value: nil for the default (the core's own line)
function M.resolve(o)
	local v = o and o.working_indicator
	local preset, over = "spinner", {}
	if type(v) == "string" then
		local first = true
		for raw in string.gmatch(v, "[^,]+") do
			local part = string.match(raw, "^%s*(.-)%s*$")
			if first then
				preset, first = part, false
			else
				local k, x = string.match(part, "^(%w+)=(.+)$")
				if k then
					over[k] = value(x)
				end
			end
		end
	elseif type(v) == "table" then
		preset = v.preset or "spinner"
		for _, k in ipairs(KEYS) do
			if v[k] ~= nil then
				over[k] = value(v[k])
			end
		end
		over.frames = v.frames
	end
	local base = data.looks[preset]
	if not base and next(over) == nil then
		return nil
	end
	local out = {}
	for k, x in pairs(base or data.looks.combined) do
		out[k] = x
	end
	for k, x in pairs(over) do
		out[k] = x
	end
	return out
end

--- install the look for `o` on mare.ui.Working (and whether tool rows hold still)
function M.apply(o)
	local U = mare.ui
	U.Working.looks, U.Working.frames, U.Working.sweeps = data.looks, data.frames, data.sweeps
	local L = M.resolve(o)
	U.ToolCall.still = L ~= nil and L.tools == "still"
	if not L then
		U.Working.render = function()
			return nil
		end
		return
	end
	U.Working.render = function(_, info)
		return draw.row(L, data, info)
	end
end

--- the label for a phase ("thinking" | "responding" | "tool" | "shell" | "exploring"): the
--- configured verb, else `default`
function M.verb(phase, default)
	local o = mare.o or mare.config or {}
	local v = type(o.working_indicator) == "table" and o.working_indicator.verbs
	local s = type(v) == "table" and v[phase]
	return type(s) == "string" and s ~= "" and s or default
end

return M
