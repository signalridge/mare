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

local function active_tool_turn(ctx)
	local ok_a, agent = pcall(ctx.get, ctx, "agent")
	if not ok_a or not agent or not agent.activity then
		return false
	end
	local ok_act, act = pcall(agent.activity, agent)
	return ok_act
		and type(act) == "table"
		and act.busy == true
		and type(act.running_tools) == "table"
		and #act.running_tools > 0
end

return function(ctx, args)
	local cmd_label = args == "config" and "/reload config" or (args ~= "" and ("/reload " .. args) or "/reload")
	if active_tool_turn(ctx) and mare.ui and mare.ui.connected and mare.ui.connected() then
		local msg = ("%s isn't available while a turn is running (Esc stops it)"):format(cmd_label)
		ui.notify(msg, "warning")
		return false, msg
	end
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
			return ctx.kernel:reload(name)
		end)
		if ok then
			ui.notify(("Reloaded %d plugin(s)"):format(#res))
		else
			notify_failure(ctx, name and ("/reload " .. name) or "/reload", "Reload failed: ", res)
		end
		for _, p in ipairs(ctx.kernel:problems()) do
			ui.notify(p, "warning")
		end
	end)
end
