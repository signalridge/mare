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
	inject = { "ui", "bus", "task" },
	config_schema = {
		watch_ms = { type = "integer", default = 2000, desc = "Poll interval of the package watcher." },
	},
	apply = function(ctx, cfg)
		local run = require("pkg.extras_list").runner(ctx)
		local panel = require("pkg.panel").create(ctx, run)
		local choose = require("pkg.choose").create(ctx, panel, run)
		local news = require("pkg.news")

		local function pkg_action(action, name, opts)
			local res = mare.pkg[action](name)
			if not res.ok then
				if res.cancelled then
					error(mare.error("cancelled", res.error or "cancelled"), 0)
				end
				error(
					mare.error("pkg.failed", res.error or ("pkg." .. action .. " failed"), { log = res.log or {} }),
					0
				)
			end
			local out_log = res.log or {}
			if opts and opts.reload then
				local ok, reloaded = pcall(mare.reload)
				if not ok then
					error(mare.error("pkg.failed", tostring(reloaded), { log = out_log }), 0)
				end
				return { log = out_log, reload = reloaded }
			end
			return { log = out_log }
		end

		local pkg = {}
		function pkg.list(_, _, kind)
			local dirs = mare.pkg.dirs(kind)
			local packages = mare.pkg.status({ manifest = true })
			return { data = packages, dirs = dirs }
		end
		function pkg.install(_, _, name, opts)
			return pkg_action("install", name, opts)
		end
		function pkg.update(_, _, name, opts)
			return pkg_action("update", name, opts)
		end
		function pkg.uninstall(_, _, name, opts)
			return pkg_action("uninstall", name, opts)
		end
		--- news() -> titles shown: NEWS.md sections for mare and enabled extras whose version
		--- changed since last seen; a fresh install only records the versions
		function pkg.news(_, _)
			return news.news()
		end
		function pkg.choose_extras(_, _)
			return choose()
		end
		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "pkg", pkg)

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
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
					local all = news.all_news()
					if #all == 0 then
						ui.notify("No update notes for this version")
						return
					end
					local lines = {}
					for _, n in ipairs(all) do
						for _, l in ipairs(news.lines(n.title, n.body)) do
							lines[#lines + 1] = l
						end
					end
					mare.ui.overlay("News", ui.Lines(lines))
				end,
			})
		end)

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
			-- the first-open offer still due (the same check the offer makes, pkg.choose)
			local config = mare.config.plugins and mare.config.plugins.onboarding
			if (not config or config.extras ~= false) and require("pkg.choose").due() then
				table.insert(checks, { name = "extras", ok = true, detail = "not chosen yet (/pkg → Extras)" })
			end
		end)

		require("pkg.watch").setup(ctx, cfg)
	end,
}
