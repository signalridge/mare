-- Shared extras recommendations and package operation runner.
local M = {}

function M.show_log(title, r)
	local lines = {}
	for _, l in ipairs(r.log or {}) do
		lines[#lines + 1] = ui.Line({ ui.Span(l) })
	end
	if r.error then
		lines[#lines + 1] = ui.Line({ ui.Span(r.error):hl("MareError") })
	end
	if #lines == 0 then
		lines[1] = ui.Line({ ui.Span("nothing to do"):hl("MareDim") })
	end
	mare.ui.overlay(title, ui.Lines(lines))
end

--- extras whose recommendation is a Lua function (mare-pkg.toml `recommended.lua`); never
--- one in conflict with an enabled extra, whichever side declares the conflict (the same
--- check as mare-pkg's `extras`)
function M.lua_recommends(e, enabled, list)
	if not e.recommend_lua or e.enabled then
		return false
	end
	for _, c in ipairs(e.conflicts or {}) do
		if enabled[c] then
			return false
		end
	end
	for _, other in ipairs(list) do
		if other.enabled then
			for _, c in ipairs(other.conflicts or {}) do
				if c == e.name then
					return false
				end
			end
		end
	end
	local chunk = loadfile(e.recommend_lua)
	if not chunk then
		return false
	end
	local ok, fn = pcall(chunk)
	if not ok or type(fn) ~= "function" then
		return false
	end
	local ok2, v = pcall(fn, { cwd = mare.cwd, name = e.name })
	return ok2 and v == true
end

-- A single runner is shared by the panel and onboarding, including cancellation.
function M.runner(ctx)
	local running
	ctx:on("frontend/abort", function()
		if running then
			running:cancel()
		end
	end)
	return function(action, name, quiet)
		local what = action .. (name and (" " .. name) or "")
		running = mare.task.token()
		mare.ui.working("pkg " .. what)
		local ok, r = pcall(mare.pkg.run, action, name, {
			cancel = running,
			on_line = function(line)
				mare.ui.working("pkg " .. what, line)
			end,
		})
		running = nil
		mare.ui.working(nil)
		if not ok then
			r = { ok = false, log = {}, error = tostring(r) }
		end
		ctx.bus:emit("pkg/done", { action = action, name = name, ok = r.ok })
		if not quiet then
			M.show_log(("pkg %s — %s"):format(what, r.ok and "done" or "failed"), r)
			if action == "sync" or action == "upgrade" or action == "restore" or action == "clean" then
				ui.notify(
					"Package changes load on /reload (new packages are installed and loaded, removed ones unloaded)"
				)
			end
		end
		return r
	end
end

return M
