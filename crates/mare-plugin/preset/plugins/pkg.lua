-- pkg: the package panel (SPEC §3.3, lazy.nvim `:Lazy` + LazyVim `:LazyExtras`) and upgrade news.
--   /pkg            Packages tab: sync / upgrade / restore / clean for everything, and every
--                   package row has its own actions (install, update, restore to the lock, clean,
--                   log, diff). Rows show the state (installed at HEAD, behind / ahead of the
--                   lock, local changes, missing, disabled, local directory, not loaded + why);
--                   type to filter. Progress shows live; Esc / Ctrl-C (interrupt) stops git.
--                   Extras tab: enabled / recommended / available — selecting toggles one
--                   (extras.json), then the packages it needs are installed through the lock.
--                   An extra hand-declared in init.lua is "not managed by the panel"; an extra
--                   another one needs shows "needed by …".
--   /news           the NEWS.md sections of the running mare and the enabled extras again
-- Package changes (sync, upgrade, an extra turned on or off, init.lua edited) apply on /reload:
-- new packages are installed and loaded, removed ones unloaded, packages' config() runs again.
-- Upgrade news (LazyVim `news`): after mare or an enabled extra changes version, its NEWS.md
-- section is printed into the scrollback once; seen versions in $XDG_STATE_HOME/mare/news.json;
-- `mare.o.news = false` turns it off. A fresh install records the versions without showing.
-- Change notices (lazy.nvim `change_detection`, notify only): when init.lua or extras.json
-- changes on disk, a notice says /reload applies it (`config.watch_ms`, 0 turns it off).
-- Sources (`mare.o.pkg`, read by mare-pkg): url_format = "https://github.com/%s.git" (short
-- names, any depth: "group/sub/repo"), allow_insecure = false (plain http:// and git://),
-- timeout = 120 (seconds per git operation), concurrency = 8, extras_sources = {}. git never
-- prompts; checkouts are <data>/packages/<host>/<path>, so each row shows its source.
-- `mare doctor` gets: git and its version, the lock, plugin names defined twice.
-- Events (emit): pkg/done {action, name?, ok}, pkg/extra {name, enabled}

return {
	name = "pkg",
	provide = { "pkg" },
	inject = { "ui" },
	optional = { "commands" },
	config = { watch_ms = 2000 },
	apply = function(ctx, cfg)
		local running -- the cancel token of the operation in progress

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
			ctx:emit("pkg/done", { action = action, name = name, ok = r.ok })
			show_log(("pkg %s — %s"):format(what, r.ok and "done" or "failed"), r)
			if action == "sync" or action == "upgrade" or action == "restore" or action == "clean" then
				ui.notify(
					"Package changes load on /reload (new packages are installed and loaded, removed ones unloaded)"
				)
			end
			return r
		end

		-- Esc / Ctrl-C (interrupt) also stops a package operation; nil keeps the dispatch going
		ctx:on("frontend/abort", function()
			if running then
				running:cancel()
			end
		end, { priority = 100 })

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
				ctx:emit("pkg/extra", { name = e.name, enabled = on })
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
		local function news_lines(title, body)
			if mare.ui and mare.ui.transform_markdown then
				body = mare.ui.transform_markdown(body, {
					message_type = "changelog",
					is_streaming = false,
					available_width = mare.ui.width and mare.ui.width() or 80,
				})
			end
			local lines = { ui.Line({ ui.Span("◆ " .. title):hl("MareAccent") }) }
			for l in (body .. "\n"):gmatch("(.-)\n") do
				lines[#lines + 1] = ui.Line({ ui.Span("  " .. l) })
			end
			return lines
		end
		local function show_news(title, body)
			mare.ui.print(ui.Lines(news_lines(title, body)))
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
		--- all_news() -> { {title, body} }: the current versions' sections again (`/news`, LazyVim
		--- `util/news.lua`), whether seen or not
		function pkg.all_news(_)
			local out = {}
			local body = section(mare.pkg.mare_news(), mare.version)
			if body then
				out[#out + 1] = { title = "What's new in mare " .. mare.version, body = body }
			end
			local eok, list = pcall(mare.pkg.extras)
			for _, e in ipairs(eok and list or {}) do
				if e.enabled and e.news and e.version then
					local b = section(mare.fs.read(e.news), e.version)
					if b then
						out[#out + 1] = { title = "What's new in " .. e.name .. " " .. e.version, body = b }
					end
				end
			end
			return out
		end
		ctx:provide("pkg", pkg)

		if ctx.commands then
			ctx.commands:register("pkg", {
				description = "Packages and extras (lazy.nvim-style panel)",
				auto_execute = true,
				run = function()
					ctx:spawn(panel)
				end,
			})
			ctx.commands:register("news", {
				description = "Show the update notes of mare and the enabled extras again",
				auto_execute = true,
				run = function()
					local all = pkg.all_news(pkg)
					if #all == 0 then
						ui.notify("No update notes for this version")
						return
					end
					local lines = {}
					for _, n in ipairs(all) do
						for _, l in ipairs(news_lines(n.title, n.body)) do
							lines[#lines + 1] = l
						end
					end
					mare.ui.overlay("News", ui.Lines(lines))
				end,
			})
		end

		ctx:on("app/ready", function()
			if mare.mode ~= "tui" or mare.o.news == false then
				return
			end
			ctx:spawn(function()
				pkg.news(pkg, ctx)
			end)
		end)

		-- mare doctor: git, the lock, plugin names defined twice (SPEC §3.3)
		ctx:on("doctor", function(checks)
			local ok, list = pcall(mare.pkg.doctor)
			for _, c in ipairs(ok and list or { { name = "packages", ok = false, detail = tostring(list) } }) do
				table.insert(checks, c)
			end
		end)

		-- change notices (lazy.nvim change_detection: notify, never reload by itself)
		if mare.mode == "tui" and (cfg.watch_ms or 0) > 0 then
			-- path → { stamp = mtime:size, text = content }; the stat is the cheap check, the
			-- content decides (a save without edits or a `touch` is not a change)
			local seen = {}
			local function stamp(path)
				local st = mare.fs.stat(path)
				return st and (tostring(st.mtime) .. ":" .. tostring(st.size)) or "missing"
			end
			local function content(path)
				local ok, text = pcall(mare.fs.read, path)
				return ok and text or false
			end
			for _, p in ipairs(mare.pkg.watched()) do
				seen[p] = { stamp = stamp(p), text = content(p) }
			end
			ctx:every(cfg.watch_ms, function()
				-- watched() follows the config: modules the last evaluation required
				for _, p in ipairs(mare.pkg.watched()) do
					local now = stamp(p)
					local old = seen[p]
					if old == nil then
						seen[p] = { stamp = now, text = content(p) }
					elseif old.stamp ~= now then
						local text = content(p)
						if text ~= old.text then
							local name = p:match("[^/\\]+$") or p
							ui.notify(("%s changed — /reload applies it"):format(name))
						end
						seen[p] = { stamp = now, text = text }
					end
				end
			end)
		end
	end,
}
