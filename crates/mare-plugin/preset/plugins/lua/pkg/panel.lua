-- pkg.panel: package & extras interactive panel and git operation runner;
-- part of the `pkg` plugin (plugins/pkg.lua).
local M = {}
local extras_list = require("pkg.extras_list")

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
		local rec = e.recommended or extras_list.lua_recommends(e, enabled, list)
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

function M.create(ctx, run)
	run = run or extras_list.runner(ctx)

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
				extras_list.show_log("extras catalog — failed", r)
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
			local sync
			if on then
				sync = run("sync")
			else
				ui.notify(("Extra %s turned off — /reload unloads it"):format(e.name))
			end
			return on and e.name or nil, sync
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
