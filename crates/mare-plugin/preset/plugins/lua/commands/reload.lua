-- /reload: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /reload. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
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
			return T("{cmd} isn't available while a turn is running (Esc stops it)", { cmd = cmd_label })
		end
		return T("{cmd} isn't available while a model request is active (Esc stops it)", { cmd = cmd_label })
	end
	if msg:find("reload already in progress", 1, true) then
		return T("{cmd} isn't available while a reload is already in progress; retry afterwards", { cmd = cmd_label })
	end
	return T("{cmd} isn't available right now: {err}", { cmd = cmd_label, err = clean_error(msg) })
end

local function notify_failure(ctx, cmd_label, fail_kind, err)
	local busy = busy_notice(ctx, cmd_label, err)
	if busy then
		ui.notify(busy, "warning")
		return
	end
	local detail = clean_error(err)
	if fail_kind == "config" then
		ui.notify(T("Config reload failed: {err}", { err = detail }), "error")
	else
		ui.notify(T("Reload failed: {err}", { err = detail }), "error")
	end
end

return function(ctx, args)
	if args == "config" and mare.reload_config then
		-- re-run init.lua, diff, reload only the affected plugins
		ctx:spawn(function()
			local ok, res = pcall(mare.reload_config)
			if not ok then
				notify_failure(ctx, "/reload config", "config", res)
				return
			end
			local changed = res.changed or {}
			local failures = res.failures or {}
			local reloaded = res.reloaded or {}
			ui.notify(
				#failures > 0 and T("Config reloaded with plugin failures; check warnings")
					or #changed == 0 and #reloaded > 0 and T(
						"Config reloaded: retried {plugins}",
						{ plugins = table.concat(reloaded, ", ") }
					)
					or #changed == 0 and T("Config reloaded: no changes")
					or T("Config reloaded: {changed} changed; reloaded {reloaded}", {
						changed = table.concat(changed, ", "),
						reloaded = #reloaded > 0 and table.concat(reloaded, ", ") or T("no plugins"),
					}),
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
				notify_failure(ctx, "/reload", "reload", err)
			end
		end)
		return
	end
	ctx:spawn(function()
		local ok, res = pcall(function()
			return ctx.kernel:reload(name)
		end)
		if ok then
			local n = #res
			ui.notify(n == 1 and T("Reloaded {n} plugin", { n = n }) or T("Reloaded {n} plugins", { n = n }))
		else
			notify_failure(ctx, name and ("/reload " .. name) or "/reload", "reload", res)
		end
		for _, p in ipairs(ctx.kernel:problems()) do
			ui.notify(p, "warning")
		end
	end)
end
