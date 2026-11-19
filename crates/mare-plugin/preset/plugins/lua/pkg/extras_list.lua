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

--- Format an extra's description and metadata for the panel and first-open chooser.
function M.detail(e)
	local detail = e.description or ""
	if #(e.required or {}) > 0 then
		detail = detail .. " · installs " .. table.concat(e.required, ", ")
	end
	if #(e.optional or {}) > 0 then
		detail = detail .. " · optional " .. table.concat(e.optional, ", ")
	end
	if #(e.extras or {}) > 0 then
		detail = detail .. " · needs " .. table.concat(e.extras, ", ")
	end
	if #(e.needed_by or {}) > 0 then
		detail = detail .. " · needed by " .. table.concat(e.needed_by, ", ")
	end
	if #(e.conflicts or {}) > 0 then
		detail = detail .. " · conflicts " .. table.concat(e.conflicts, ", ")
	end
	if e.source and e.source ~= mare.pkg.extras_repo then
		detail = detail .. " · from " .. e.source
	end
	return detail
end

-- A single runner is shared by the panel and onboarding, including cancellation.
function M.runner(ctx)
	local running
	local function cancel()
		if running then
			running:cancel()
			return true
		end
		return false
	end
	ctx:on("frontend/abort", cancel)
	ctx:inject({ "ui" }, function(sub)
		sub.ui:handler("interrupt", "pkg", { order = 10 }, cancel)
	end)
	local function call(label, fn)
		running = mare.task.token()
		mare.ui.working(label)
		local ok, r = pcall(fn, {
			cancel = running,
			on_line = function(line)
				mare.ui.working(label, line)
			end,
		})
		running = nil
		mare.ui.working(nil)
		if not ok then
			r = { ok = false, log = {}, error = tostring(r) }
		end
		return r
	end
	return function(action, name, quiet)
		if action == "fetch_catalog" then
			return call(name or "Fetching the extras catalog", mare.pkg.fetch_catalog)
		end
		local what = action .. (name and (" " .. name) or "")
		local r = call("pkg " .. what, function(opts)
			return mare.pkg.run(action, name, opts)
		end)
		ctx.bus:emit("pkg/completed", { action = action, name = name, status = r.ok and "completed" or "failed" })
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
