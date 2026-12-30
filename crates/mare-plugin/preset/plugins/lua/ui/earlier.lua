-- ui.earlier: the replay window of a resumed / navigated transcript. `session/loaded` draws the
-- last `page` messages; /earlier redraws one page more, from the agent's current messages (like
-- dim's /earlier window rebuild). Part of the `ui` plugin; constructed by ui.transcript, which
-- passes its `replay(ev, limit)` (returns how many messages stayed hidden).
local T = mare.i18n.bind("ui")

return function(ctx, replay, page)
	local loaded -- { ev, limit, hidden } of the last replay; nil in a new session
	local M = {}

	local function show(ev, limit)
		loaded = { ev = ev, limit = limit, hidden = replay(ev, limit) }
	end

	function M.loaded(ev)
		show(ev, page)
	end

	function M.reset()
		loaded = nil
	end

	--- /earlier: redraw the replay with one more page of older messages
	function M.run()
		if not loaded or loaded.hidden == 0 then
			ui.notify(T("Beginning of conversation"), "info")
			return
		end
		local agent = ctx:get("agent")
		if agent and agent:get().busy then
			ui.notify(T("/earlier isn't available while a turn is running (Esc stops it)"), "warning")
			return
		end
		local ev = setmetatable(
			{ messages = agent and agent:messages() or loaded.ev.messages },
			{ __index = loaded.ev }
		)
		show(ev, loaded.limit + page)
	end

	return M
end
