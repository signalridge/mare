-- pkg: the package panel (SPEC §3.3, lazy.nvim `:Lazy` + LazyVim `:LazyExtras`) and upgrade news.
--   /pkg            Packages tab: sync / upgrade / restore / clean, per-package upgrade and state
--                   (installed, local directory, missing, local changes, not loaded + why);
--                   Extras tab: enabled / recommended / available — selecting toggles one
--                   (extras.json), then the packages it needs are installed through the lock
-- Upgrade news (LazyVim `news`): after mare or an enabled extra changes version, its NEWS.md
-- section is printed into the scrollback once; seen versions in $XDG_STATE_HOME/mare/news.json;
-- `mare.o.news = false` turns it off. A fresh install records the versions without showing.
-- Events (emit): pkg/done {action, ok}, pkg/extra {name, enabled}

return {
	name = "pkg",
	provide = { "pkg" },
	inject = { "ui" },
	optional = { "commands" },
	config = {},
	apply = function(ctx)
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

		local function run(action, name)
			ui.notify(("pkg: %s%s …"):format(action, name and (" " .. name) or ""))
			local r = mare.pkg.run(action, name)
			ctx:emit("pkg/done", { action = action, ok = r.ok })
			show_log(("pkg %s%s — %s"):format(action, name and (" " .. name) or "", r.ok and "done" or "failed"), r)
			if r.ok and (action == "sync" or action == "upgrade" or action == "restore") then
				ui.notify("Package changes load on /reload or the next start")
			end
			return r
		end

		local function state(p)
			if p["local"] then
				return "local directory"
			elseif not p.installed then
				return "missing — sync installs it"
			elseif p.problem then
				return "not loaded: " .. p.problem
			elseif p.dirty then
				return "installed · local changes"
			end
			return "installed" .. (p.commit and (" · " .. p.commit:sub(1, 12)) or "")
		end

		--- extras whose recommendation is a Lua function (mare-pkg.toml `recommended.lua`)
		local function lua_recommends(e, enabled)
			if not e.recommend_lua or e.enabled then
				return false
			end
			for _, c in ipairs(e.conflicts or {}) do
				if enabled[c] then
					return false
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
				local rec = e.recommended or lua_recommends(e, enabled)
				local g = e.enabled and 1 or (rec and 2 or 3)
				local mark = ({ "✓ ", "★ ", "· " })[g]
				local detail = e.description or ""
				if #(e.required or {}) > 0 then
					detail = detail .. " · installs " .. table.concat(e.required, ", ")
				end
				if #(e.optional or {}) > 0 then
					detail = detail .. " · optional " .. table.concat(e.optional, ", ")
				end
				if #(e.conflicts or {}) > 0 then
					detail = detail .. " · conflicts " .. table.concat(e.conflicts, ", ")
				end
				table.insert(groups[g], {
					label = mark .. e.name .. (g == 2 and "  (recommended here)" or ""),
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
					detail = "newest revisions allowed by each version; updates the lock",
					action = "upgrade",
				},
				{
					label = "⟲ Restore",
					detail = "check every package out at its locked commit (lock unchanged)",
					action = "restore",
				},
				{ label = "✗ Clean", detail = "remove checkouts no longer declared", action = "clean" },
			}
			local ok, rows = pcall(mare.pkg.status)
			if not ok then
				items[#items + 1] = { label = "Packages unavailable: " .. tostring(rows), action = "none" }
				return items
			end
			for _, p in ipairs(rows) do
				items[#items + 1] = { label = p.name, detail = state(p), action = "package", pkg = p }
			end
			return items
		end

		local function panel(tab)
			local pkgs, extras = packages_items(), extras_items()
			local i, t = ui.select({
				title = "Packages",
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
				local r = mare.pkg.fetch_catalog()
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
				ctx:emit("pkg/extra", { name = e.name, enabled = on })
				if on then
					run("sync")
				else
					ui.notify(("Extra %s turned off — /reload or restart to unload it"):format(e.name))
				end
				return
			elseif it.action == "package" then
				local p = it.pkg
				if p["local"] then
					ui.notify(p.name .. " is a local directory (" .. p.dir .. "): nothing to install or upgrade")
					return
				end
				run("upgrade", p.name)
				return
			end
			run(it.action)
		end

		if ctx.commands then
			ctx.commands:register("pkg", {
				description = "Packages and extras (lazy.nvim-style panel)",
				auto_execute = true,
				run = function()
					ctx:spawn(panel)
				end,
			})
		end

		-- upgrade news ------------------------------------------------------------------------
		local news_path = mare.paths.state .. "/news.json"
		local function section(text, version)
			if not text then
				return nil
			end
			local out, on = {}, false
			for line in (text .. "\n"):gmatch("(.-)\n") do
				local v = line:match("^##%s+v?([%w%.%-]+)")
				if v then
					if on then
						break
					end
					on = (v == version)
				elseif on then
					out[#out + 1] = line
				end
			end
			local s = table.concat(out, "\n"):gsub("^%s+", ""):gsub("%s+$", "")
			return s ~= "" and s or nil
		end
		local function show_news(title, body)
			local lines = { ui.Line({ ui.Span("◆ " .. title):hl("MareAccent") }) }
			for l in (body .. "\n"):gmatch("(.-)\n") do
				lines[#lines + 1] = ui.Line({ ui.Span("  " .. l) })
			end
			mare.ui.print(ui.Lines(lines))
		end
		local pkg = {}
		--- news() -> titles shown: NEWS.md sections for mare and enabled extras whose version
		--- changed since last seen; a fresh install only records the versions
		function pkg.news(_, _)
			local shown = {}
			local raw = mare.fs.read(news_path)
			local first = raw == nil
			local ok, seen = pcall(mare.json.decode, raw or "{}")
			seen = (ok and type(seen) == "table") and seen or {}
			seen.version = 1
			seen.seen = seen.seen or {}
			local changed = false
			local function check(key, version, text, title)
				if not version or seen.seen[key] == version then
					return
				end
				if not first and seen.seen[key] ~= nil then
					local body = section(text, version)
					if body then
						show_news(title .. " " .. version, body)
						shown[#shown + 1] = title .. " " .. version
					end
				end
				seen.seen[key] = version
				changed = true
			end
			check("mare", mare.version, mare.pkg.mare_news(), "What's new in mare")
			local eok, list = pcall(mare.pkg.extras)
			for _, e in ipairs(eok and list or {}) do
				if e.enabled and e.news then
					check("extra:" .. e.name, e.version, mare.fs.read(e.news), "What's new in " .. e.name)
				end
			end
			if changed then
				pcall(mare.fs.write, news_path, mare.json.encode(seen), { mode = 384 })
			end
			return shown
		end
		ctx:provide("pkg", pkg)
		ctx:on("app/ready", function()
			if mare.mode ~= "tui" or mare.o.news == false then
				return
			end
			ctx:spawn(function()
				pkg.news(pkg, ctx)
			end)
		end)
	end,
}
