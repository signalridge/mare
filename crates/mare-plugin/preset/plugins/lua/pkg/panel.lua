-- pkg.panel: package & extras interactive panel and git operation runner;
-- part of the `pkg` plugin (plugins/pkg.lua).
local M = {}

local function show_log(title, r)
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

local function short(c)
	return c and c:sub(1, 12) or nil
end

local function state(p)
	if p.disabled then
		return "disabled (enabled = false): not installed or loaded; its lock entry is kept"
	elseif p["local"] then
		return "local directory"
	elseif not p.installed then
		return "missing — sync installs it"
	elseif p.problem then
		return "not loaded: " .. p.problem
	end
	local s = "installed" .. (p.commit and (" · " .. short(p.commit)) or "")
	if p.commit and p.locked and p.commit ~= p.locked then
		s = s .. " · lock " .. short(p.locked) .. " (restore goes back)"
	end
	if p.branch then
		s = s .. " · " .. p.branch
	end
	if p.dirty then
		s = s .. " · local changes"
	end
	return s
end

--- extras whose recommendation is a Lua function (mare-pkg.toml `recommended.lua`); never
--- one in conflict with an enabled extra, whichever side declares the conflict (the same
--- check as mare-pkg's `extras`)
local function lua_recommends(e, enabled, list)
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

local function extras_items()
	local ok, list = pcall(mare.pkg.extras)
	if not ok then
		return { { label = "Extras unavailable: " .. tostring(list), action = "none" } }
	end
	if #list == 0 then
		return {
			{
				label = "Fetch the extras catalog (" .. mare.pkg.extras_repo .. ")",
				detail = "lists the official optional plugins; nothing is enabled",
				action = "fetch",
			},
		}
	end
	local enabled = {}
	for _, e in ipairs(list) do
		if e.enabled then
			enabled[e.name] = true
		end
	end
	local groups = { {}, {}, {} } -- enabled, recommended, available
	for _, e in ipairs(list) do
		local rec = e.recommended or lua_recommends(e, enabled, list)
		local g = e.enabled and 1 or (rec and 2 or 3)
		local mark = ({ "✓ ", "★ ", "· " })[g]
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
		local suffix = g == 2 and "  (recommended here)" or ""
		if e.enabled and e.managed == false then
			suffix = "  (init.lua — not managed by the panel)"
		end
		table.insert(groups[g], {
			label = mark .. e.name .. suffix,
			detail = detail,
			action = "toggle",
			extra = e,
		})
	end
	local items = {}
	for _, g in ipairs(groups) do
		for _, it in ipairs(g) do
			items[#items + 1] = it
		end
	end
	return items
end

local function packages_items()
	local items = {
		{ label = "⟳ Sync", detail = "install missing packages at the locked commits", action = "sync" },
		{
			label = "↑ Upgrade all",
			detail = "newest revisions allowed by each version; updates the lock, lists new commits",
			action = "upgrade",
		},
		{
			label = "⟲ Restore",
			detail = "check every package out at its locked commit (lock unchanged)",
			action = "restore",
		},
		{
			label = "✗ Clean",
			detail = "remove checkouts no longer declared (never ones with local changes) and stale lock entries",
			action = "clean",
		},
	}
	local ok, rows = pcall(mare.pkg.status)
	if not ok then
		items[#items + 1] = { label = "Packages unavailable: " .. tostring(rows), action = "none" }
		return items
	end
	for _, p in ipairs(rows) do
		local detail = state(p)
		if not p["local"] and p.url ~= p.name then
			detail = detail .. " · " .. p.url -- the same path on two hosts stays distinguishable
		end
		local label = (p.disabled and "○ " or "● ") .. (p.display or p.name)
		items[#items + 1] = { label = label, detail = detail, action = "package", pkg = p }
	end
	return items
end

--- the actions one package row offers (lazy.nvim `view/config.lua` per-plugin keys)
local function row_actions(p)
	local acts = {}
	local function add(label, action, detail)
		acts[#acts + 1] = { label = label, action = action, detail = detail }
	end
	if p.disabled then
		if p.installed then
			add("✗ Clean", "clean", "remove its checkout (kept when it has local changes)")
		end
	elseif not p.installed then
		add("⤓ Install", "sync", "install it at the locked commit (or the newest allowed)")
	else
		add("↑ Update", "upgrade", "newest revision its version allows; updates the lock")
		add("⟲ Restore", "restore", "back to the locked commit")
	end
	if p.installed and not p["local"] then
		add("☰ Log", "log", "recent commits, the locked one marked")
		add("± Diff", "diff", "local changes and lock → HEAD")
	end
	return acts
end

function M.create(ctx)
	local running -- the cancel token of the operation in progress

	local function run(action, name)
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
		show_log(("pkg %s — %s"):format(what, r.ok and "done" or "failed"), r)
		if action == "sync" or action == "upgrade" or action == "restore" or action == "clean" then
			ui.notify("Package changes load on /reload (new packages are installed and loaded, removed ones unloaded)")
		end
		return r
	end

	-- Esc / Ctrl-C (interrupt) also stops a package operation; nil keeps the dispatch going (its
	-- place among the listeners doesn't matter: it only cancels its own operation)
	ctx:on("frontend/abort", function()
		if running then
			running:cancel()
		end
	end)

	local function panel(tab)
		local pkgs, extras = packages_items(), extras_items()
		local i, t = ui.select({
			title = "Packages (type to filter)",
			tabs = {
				{ name = "Packages", items = pkgs },
				{ name = "Extras", items = extras },
			},
			tab = tab or 1,
		})
		if not i then
			return
		end
		local it = (t == 2 and extras or pkgs)[i]
		if not it or it.action == "none" then
			return
		elseif it.action == "fetch" then
			mare.ui.working("pkg: fetching the extras catalog")
			local r = mare.pkg.fetch_catalog()
			mare.ui.working(nil)
			if not r.ok then
				show_log("extras catalog — failed", r)
				return
			end
			return panel(2)
		elseif it.action == "toggle" then
			local e = it.extra
			local on = not e.enabled
			local ok, err = mare.pkg.set_extra(e.name, on)
			if not ok then
				ui.notify(tostring(err), "warning")
				return panel(2)
			end
			ctx.bus:emit("pkg/extra", { name = e.name, enabled = on })
			if on then
				run("sync")
			else
				ui.notify(("Extra %s turned off — /reload unloads it"):format(e.name))
			end
			return
		elseif it.action == "package" then
			local p = it.pkg
			if p["local"] then
				ui.notify(p.name .. " is a local directory (" .. p.dir .. "): nothing to install or upgrade")
				return
			end
			local acts = row_actions(p)
			if #acts == 0 then
				ui.notify(p.name .. ": " .. state(p))
				return
			end
			local j = ui.select({ title = (p.display or p.name) .. " — " .. state(p), items = acts })
			if j and acts[j] then
				run(acts[j].action, p.name)
			end
			return
		end
		run(it.action)
	end

	return panel
end

return M
