-- /reload: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /reload. Runs in the commands plugin's env.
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

local function busy_notice(ctx, cmd_label, err)
	local msg = type(err) == "table" and err.code == "busy" and tostring(err.message or "") or nil
	if not msg then
		return nil
	end
	if msg:find("model request is active", 1, true) then
		if require("commands.availability").busy(ctx) then
			return ("%s isn't available while a turn is running (Esc stops it)"):format(cmd_label)
		end
		return ("%s isn't available while a model request is active (Esc stops it)"):format(cmd_label)
	end
	if msg:find("reload already in progress", 1, true) then
		return ("%s isn't available while a reload is already in progress; retry afterwards"):format(cmd_label)
	end
	return ("%s isn't available right now: %s"):format(cmd_label, clean_error(msg))
end

local function notify_failure(ctx, cmd_label, fail_prefix, err)
	local busy = busy_notice(ctx, cmd_label, err)
	if busy then
		ui.notify(busy, "warning")
		return
	end
	ui.notify(fail_prefix .. clean_error(err), "error")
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

return function(ctx, args)
	if args == "config" and mare.reload_config then
		-- re-run init.lua, diff, reload only the affected plugins
		ctx:spawn(function()
			local ok, res = pcall(mare.reload_config)
			if not ok then
				notify_failure(ctx, "/reload config", "Config reload failed: ", res)
				return
			end
			local changed = res.changed or {}
			local failures = res.failures or {}
			local reloaded = res.reloaded or {}
			ui.notify(
				#failures > 0 and "Config reloaded with plugin failures; check warnings"
					or #changed == 0 and #reloaded > 0 and ("Config reloaded: retried %s"):format(
						table.concat(reloaded, ", ")
					)
					or #changed == 0 and "Config reloaded: no changes"
					or ("Config reloaded: %s changed; reloaded %s"):format(
						table.concat(changed, ", "),
						#reloaded > 0 and table.concat(reloaded, ", ") or "no plugins"
					),
				#failures > 0 and "warning" or "success"
			)
			for _, failure in ipairs(failures) do
				ui.notify(failure, "error")
			end
			for _, w in ipairs(res.warnings or {}) do
				ui.notify(w, "warning")
			end
		end)
		return
	end
	local name = args ~= "" and args or nil
	if not name and mare.reload then
		-- full reload: init.lua again, new packages installed and loaded,
		-- removed ones unloaded, packages' config() again; reported by `reload/completed`
		-- (this plugin is reloaded too, so the new instance shows the summary)
		ctx:spawn(function()
			local ok, err = pcall(mare.reload)
			if not ok then
				notify_failure(ctx, "/reload", "Reload failed: ", err)
			end
		end)
		return
	end
	ctx:spawn(function()
		local ok, res = pcall(function()
			return ctx.kernel:reload_report(name)
		end)
		if ok then
			local failure_lines, target_failed = collect_failure_lines(res, name)
			local target_status = name and mare.plugins.status(name) or nil
			if #failure_lines > 0 then
				if name and not target_failed and target_status and target_status.active then
					ui.notify(("Reloaded %s with plugin failures; check warnings"):format(name), "warning")
				end
				for _, line in ipairs(failure_lines) do
					ui.notify(line, "error")
				end
			elseif name and target_status and not target_status.active then
				local detail = (target_status.failure and target_status.failure.summary)
					or "plugin is not active; see /plugins"
				ui.notify(format_plugin_failure(name, false, detail), "error")
			else
				ui.notify(("Reloaded %d plugin(s)"):format(#(res.applied or {})))
			end
		else
			notify_failure(ctx, name and ("/reload " .. name) or "/reload", "Reload failed: ", res)
		end
		for _, p in ipairs(ctx.kernel:problems()) do
			ui.notify(p, "warning")
		end
	end)
end
