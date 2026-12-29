-- plugins.pending_reload: the full reload that loads plugins the `plugins` tool enabled.
-- A reload is refused while a model step runs and replaces this plugin too, so the request waits
-- in a `mare.shared` table (kept across reloads) and the plugin instance that sees the end of the
-- reload reports it. `take` removes the entry before anything is sent: one notice per request.
local M = {}

-- waits between refused reloads; after the last one the user is asked to run /reload
local BACKOFF_MS = { 1000, 2000, 4000, 8000, 16000 }

function M.create(ctx)
	---@type {entry?: {names: string[], session_id?: string, tries: integer, phase: "queued"|"reloading"}}
	local shared = mare.shared("plugins.pending_reload")
	local timer
	local pending = {}

	local function stop_timer()
		if timer then
			timer:abort()
			timer = nil
		end
	end

	local function take()
		local entry = shared.entry
		shared.entry = nil
		stop_timer()
		return entry
	end

	--- Tell the model with the next request, in the session that asked; no turn is started.
	local function tell(entry, text)
		local agent = ctx:get("agent")
		if agent and agent:get().session_id == entry.session_id then
			agent:notify("[plugins] " .. text)
		end
	end

	local function give_up(why)
		local entry = take()
		local names = table.concat(entry.names, ", ")
		ctx.ui:notify(("%s enabled but not loaded yet (%s) — run /reload"):format(names, why), "warning")
		tell(entry, ("%s enabled but not loaded yet (%s); ask the user to run /reload"):format(names, why))
	end

	local function wait_retry(entry)
		stop_timer()
		timer = ctx:after(BACKOFF_MS[math.max(entry.tries, 1)], function()
			timer = nil
			pending.attempt()
		end)
	end

	--- Run the queued reload. On success `finish` has reported it: `reload/completed` is emitted
	--- before `mare.reload` returns, to whichever instance of this plugin is alive then.
	function pending.attempt()
		local entry = shared.entry
		if not entry or entry.phase ~= "queued" then
			return
		end
		entry.phase = "reloading"
		stop_timer()
		local ok, res = pcall(mare.reload)
		if ok or shared.entry ~= entry then
			return
		end
		local err = res --[[@as any]]
		if type(err) ~= "table" or err.code ~= "busy" then
			return give_up(require("mare_lib").error_message(err) or "reload failed")
		end
		entry.phase = "queued"
		entry.tries = entry.tries + 1
		if entry.tries > #BACKOFF_MS then
			return give_up("busy")
		end
		wait_retry(entry)
	end

	--- Ask for a reload at the end of the turn; plugins enabled in one turn share it.
	function pending.queue(name)
		local agent = ctx:get("agent")
		local entry = shared.entry or { names = {} }
		entry.names[#entry.names + 1] = name
		entry.session_id = agent and agent:get().session_id or nil
		entry.tries, entry.phase = 0, "queued"
		shared.entry = entry
	end

	--- A full reload ended, whoever asked for it: report what became of the enabled plugins.
	function pending.finish()
		local entry = take()
		local lines = {}
		for _, name in ipairs(entry.names) do
			local status = mare.plugins.status(name)
			if status.active then
				lines[#lines + 1] = name .. " is now enabled and loaded"
			else
				lines[#lines + 1] = ("%s is enabled but did not load: %s"):format(
					name,
					status.failure and status.failure.summary or "see /plugins"
				)
			end
		end
		tell(entry, table.concat(lines, "\n"))
	end

	--- This plugin was replaced while a request waited: keep retrying it.
	function pending.resume()
		if shared.entry.phase == "queued" then
			wait_retry(shared.entry)
		end
	end

	return pending
end

return M
