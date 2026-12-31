-- /reload: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /reload. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
local reload_report = require("mare_lib.reload_report")
local clean_error = reload_report.clean_error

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
			return ctx.kernel:reload_report(name)
		end)
		if ok then
			local failure_lines, target_failed = reload_report.collect_failure_lines(res, name, true)
			local target_status = name and mare.plugins.status(name) or nil
			if #failure_lines > 0 then
				if name and not target_failed and target_status and target_status.active then
					ui.notify(T("Reloaded {name} with plugin failures; check warnings", { name = name }), "warning")
				end
				for _, line in ipairs(failure_lines) do
					ui.notify(line, "error")
				end
			elseif name and target_status and not target_status.active then
				local detail = (target_status.failure and target_status.failure.summary)
					or T("plugin is not active; see /plugins")
				ui.notify(reload_report.format_plugin_failure(name, false, detail, true), "error")
			else
				ui.notify(T("Reloaded {n} plugin(s)", { n = #(res.applied or {}) }))
			end
		else
			notify_failure(ctx, name and ("/reload " .. name) or "/reload", "reload", res)
		end
		for _, p in ipairs(ctx.kernel:problems()) do
			ui.notify(p, "warning")
		end
	end)
end
