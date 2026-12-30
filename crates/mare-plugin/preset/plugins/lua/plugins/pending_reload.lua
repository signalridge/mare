-- plugins.pending_reload: queued reloads requested by the `plugins` tool (`enable` and `reload`).
-- A reload is refused while a model step runs, and a full reload replaces this plugin too, so the
-- request and the per-session "Reload for this session" set live in `mare.shared` (kept across
-- reloads). The instance that finishes the reload reports it once (`take` clears the entry first).
local M = {}

-- waits between refused reloads; after the last one the user is asked to run /reload
local BACKOFF_MS = { 1000, 2000, 4000, 8000, 16000 }

local function clean_error(err)
	local lib = require("mare_lib")
	local msg = lib.error_message(err) or "unknown error"
	msg = msg:match("^(.-)%s*stack traceback:") or msg
	while msg:find("^runtime error: ") do
		msg = msg:sub(16)
	end
	msg = msg:gsub("^kernel%.[%w_]+ failed:%s*", "")
	local cleaned = lib.clean_error(msg)
	return cleaned ~= "" and cleaned or (msg:gsub("%s+$", ""))
end

local function has_item(list, value)
	for _, item in ipairs(list or {}) do
		if item == value then
			return true
		end
	end
	return false
end

local function failure_for(report, id)
	local prefix = "plugin " .. id .. " failed"
	for _, line in ipairs(report and report.failures or {}) do
		if type(line) == "string" and (line == prefix or line:sub(1, #prefix + 2) == prefix .. ": ") then
			return line == prefix and "failed to apply" or clean_error(line:sub(#prefix + 3))
		end
	end
	return nil
end

local function format_plugin_failure(name, active, detail)
	local state = active and "previous version stays active" or "previous version is no longer active"
	return ("%s reload failed (%s): %s"):format(name, state, detail)
end

local function is_plugin_failure_line(line, failed_ids)
	for id in pairs(failed_ids) do
		local prefix = "plugin " .. id .. " failed"
		if line == prefix or line:sub(1, #prefix + 2) == prefix .. ": " then
			return true
		end
	end
	return false
end

local function collect_failure_lines(report, target)
	local lines = {}
	local failed_list = report and report.failed_plugins or {}
	local failed_ids = {}
	local ordered = {}
	if target and has_item(failed_list, target) then
		ordered[#ordered + 1] = target
		failed_ids[target] = true
	end
	for _, id in ipairs(failed_list) do
		if not failed_ids[id] then
			ordered[#ordered + 1] = id
			failed_ids[id] = true
		end
	end
	for _, id in ipairs(ordered) do
		local status = mare.plugins.status(id)
		local detail = failure_for(report, id)
			or (status.failure and status.failure.summary)
			or "plugin failed to apply; see /plugins"
		lines[#lines + 1] = format_plugin_failure(id, status.active, detail)
	end
	for _, line in ipairs(report and report.failures or {}) do
		if type(line) == "string" and not is_plugin_failure_line(line, failed_ids) then
			lines[#lines + 1] = clean_error(line)
		end
	end
	return lines, target ~= nil and failed_ids[target] == true
end

local function add_unique(list, value)
	for _, existing in ipairs(list) do
		if existing == value then
			return
		end
	end
	list[#list + 1] = value
end

function M.create(ctx)
	---@class mare.PendingReloadEntry
	---@field kind "full"|"plugin"
	---@field names string[]
	---@field enabled table<string, boolean>
	---@field done string[]
	---@field wake boolean
	---@field session_id? string
	---@field session_epoch? string
	---@field turn_id? string
	---@field tries integer
	---@field phase "queued"|"reloading"

	---@type {entry?: mare.PendingReloadEntry, remember?: {epoch: string, names: table<string, "plugin"|"full">}}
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

	local function editor_empty()
		local ui_svc = ctx:get("ui")
		if not ui_svc or type(ui_svc.editor_state) ~= "function" then
			return true
		end
		local ok, st = pcall(ui_svc.editor_state, ui_svc)
		if not ok or type(st) ~= "table" then
			return true
		end
		return st.empty == true or (st.text == "" and #(st.images or {}) == 0)
	end

	--- Tell the model in the session that asked. Waking is skipped if the user is already typing
	--- a prompt so the notice joins that prompt instead of starting a competing turn.
	local function tell(entry, text, wake)
		local agent = ctx:get("agent")
		if not agent or agent:get().session_id ~= entry.session_id then
			return
		end
		if entry.session_epoch and ctx.kernel:session_epoch() ~= entry.session_epoch then
			return
		end
		local should_wake = wake == true and editor_empty()
		agent:notify("[plugins] " .. text, should_wake and { wake = true } or nil)
	end

	local function label_for(entry)
		if #entry.names > 0 then
			return table.concat(entry.names, ", ")
		end
		return "plugins"
	end

	local function has_enabled(entry)
		for _ in pairs(entry.enabled or {}) do
			return true
		end
		return false
	end

	local function give_up(why, wake)
		local entry = take()
		if not entry then
			return
		end
		local names = label_for(entry)
		if has_enabled(entry) then
			ctx.ui:notify(("%s enabled but not loaded yet (%s) — run /reload"):format(names, why), "warning")
			tell(entry, ("%s enabled but not loaded yet (%s); ask the user to run /reload"):format(names, why), wake)
		else
			ctx.ui:notify(("%s not reloaded yet (%s) — run /reload"):format(names, why), "warning")
			tell(entry, ("%s not reloaded yet (%s); ask the user to run /reload"):format(names, why), wake)
		end
	end

	local function wait_retry(entry)
		stop_timer()
		timer = ctx:after(BACKOFF_MS[math.max(entry.tries, 1)], function()
			timer = nil
			pending.attempt()
		end)
	end

	local function ensure_entry(kind, wake)
		local agent = ctx:get("agent")
		local entry = shared.entry or { names = {}, enabled = {}, done = {}, kind = kind, wake = false }
		entry.enabled = entry.enabled or {}
		entry.done = entry.done or {}
		if kind == "full" then
			entry.kind = "full"
		end
		if wake then
			entry.wake = true
		end
		entry.session_id = agent and agent:get().session_id or nil
		entry.session_epoch = ctx.kernel:session_epoch()
		entry.turn_id = agent and agent:get().turn_id or nil
		entry.tries, entry.phase = 0, "queued"
		shared.entry = entry
		return entry
	end

	local function attempt_plugin(entry)
		while #entry.names > 0 do
			local name = entry.names[1]
			local ok, res = pcall(function()
				return ctx.kernel:reload_report(name)
			end)
			if shared.entry ~= entry then
				return
			end
			if not ok then
				local err = res --[[@as any]]
				if type(err) == "table" and err.code == "busy" then
					entry.phase = "queued"
					entry.tries = entry.tries + 1
					if entry.tries > #BACKOFF_MS then
						return give_up("busy", false)
					end
					return wait_retry(entry)
				end
				local status = mare.plugins.status(name)
				entry.done[#entry.done + 1] = format_plugin_failure(name, status.active, clean_error(err))
			else
				local failure_lines, target_failed = collect_failure_lines(res, name)
				local status = mare.plugins.status(name)
				if not target_failed then
					if status.active then
						entry.done[#entry.done + 1] = name .. " reloaded"
					else
						local detail = (status.failure and status.failure.summary)
							or "plugin is not active; see /plugins"
						entry.done[#entry.done + 1] = format_plugin_failure(name, false, detail)
					end
				end
				for _, line in ipairs(failure_lines) do
					entry.done[#entry.done + 1] = line
				end
			end
			table.remove(entry.names, 1)
			entry.tries = 0
		end
		local done = take()
		if done and #done.done > 0 then
			tell(done, table.concat(done.done, "\n"), done.wake)
		end
	end

	--- Run the queued reload. On full-reload success `finish` reports it: `reload/completed` is
	--- emitted before `mare.reload` returns, to whichever instance of this plugin is alive then.
	function pending.attempt()
		local entry = shared.entry
		if not entry or entry.phase ~= "queued" then
			return
		end
		entry.phase = "reloading"
		stop_timer()
		if entry.kind == "plugin" then
			return attempt_plugin(entry)
		end
		local ok, res = pcall(mare.reload)
		if ok or shared.entry ~= entry then
			return
		end
		local err = res --[[@as any]]
		if type(err) ~= "table" or err.code ~= "busy" then
			return give_up(clean_error(err), entry.wake)
		end
		entry.phase = "queued"
		entry.tries = entry.tries + 1
		if entry.tries > #BACKOFF_MS then
			return give_up("busy", false)
		end
		wait_retry(entry)
	end

	--- If the turn that requested the reload was interrupted (Esc / cancel), keep the reload
	--- running but deliver the notice without waking a new turn.
	function pending.on_turn_completed(ev)
		local entry = shared.entry
		if not entry or not ev then
			return
		end
		if entry.turn_id and ev.turn_id and ev.turn_id ~= entry.turn_id then
			return
		end
		if ev.status == "cancelled" or ev.termination_reason == "interrupted" then
			entry.wake = false
		end
	end

	--- Ask for a full reload after enabling a catalog plugin; plugins enabled in one turn share it.
	function pending.queue(name)
		local entry = ensure_entry("full", false)
		add_unique(entry.names, name)
		entry.enabled[name] = true
	end

	--- Ask for a single-plugin or full reload that wakes a new turn when it finishes.
	function pending.queue_reload(name, kind)
		local entry = ensure_entry(kind, true)
		if name then
			add_unique(entry.names, name)
		end
	end

	--- True if the user chose "Reload for this session" for `name` in the current session epoch
	--- at a scope covering `kind` ("full" covers "plugin", never the reverse).
	function pending.is_remembered(name, kind)
		if not name then
			return false
		end
		local rem = shared.remember
		if not rem or rem.epoch ~= ctx.kernel:session_epoch() then
			return false
		end
		local level = rem.names[name]
		return level == "full" or (level == "plugin" and kind == "plugin")
	end

	--- Remember the user's reload approval for `name` in the current session epoch only.
	function pending.remember(name, kind)
		if not name then
			return
		end
		local epoch = ctx.kernel:session_epoch()
		if not shared.remember or shared.remember.epoch ~= epoch then
			shared.remember = { epoch = epoch, names = {} }
		end
		if kind == "full" or not shared.remember.names[name] then
			shared.remember.names[name] = kind
		end
	end

	--- A full reload ended, whoever asked for it: report what became of the requested plugins.
	function pending.finish(report)
		local entry = take()
		if not entry then
			return
		end
		local lines = {}
		for _, line in ipairs(entry.done or {}) do
			lines[#lines + 1] = line
		end
		if #entry.names == 0 then
			local reloaded = #(report and report.reloaded or {})
			local parts = { ("reloaded %d plugin(s)"):format(reloaded) }
			if #(report and report.added or {}) > 0 then
				parts[#parts + 1] = "started " .. table.concat(report.added, ", ")
			end
			if #(report and report.removed or {}) > 0 then
				parts[#parts + 1] = "unloaded " .. table.concat(report.removed, ", ")
			end
			lines[#lines + 1] = table.concat(parts, " · ")
			for _, f in ipairs(mare.plugins.failures()) do
				lines[#lines + 1] = f.summary
			end
		else
			for _, name in ipairs(entry.names) do
				local status = mare.plugins.status(name)
				local was_enabled = entry.enabled and entry.enabled[name]
				if status.active then
					lines[#lines + 1] = was_enabled and (name .. " is now enabled and loaded")
						or (name .. " is now loaded")
				elseif status.failure then
					lines[#lines + 1] = was_enabled
							and ("%s is enabled but did not load: %s"):format(name, status.failure.summary)
						or ("%s did not load: %s"):format(name, status.failure.summary)
				elseif not status.defined and not was_enabled then
					lines[#lines + 1] = name .. " was not found or did not load (check the plugin name and file path)"
				else
					lines[#lines + 1] = was_enabled and (name .. " is enabled but did not load (see /plugins)")
						or (name .. " is defined but not active (see /plugins)")
				end
			end
		end
		tell(entry, table.concat(lines, "\n"), entry.wake)
	end

	--- This plugin was replaced while a request waited: keep retrying it.
	function pending.resume()
		if shared.entry and shared.entry.phase == "queued" then
			wait_retry(shared.entry)
		end
	end

	return pending
end

return M
