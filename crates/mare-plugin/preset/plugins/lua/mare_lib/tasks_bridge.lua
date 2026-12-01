-- Internal host-VM bridge between `tasks` and sibling built-ins (`subagent`, `agents`, `ui`).
-- Lives in the shared `"core"` Lua partition without exposing `_`-prefixed fields on `mare_lib`.
local current = nil

return {
	get = function()
		return current
	end,
	set = function(bridge)
		current = bridge
	end,
	clear_if = function(bridge)
		if current == bridge then
			current = nil
		end
	end,
}
