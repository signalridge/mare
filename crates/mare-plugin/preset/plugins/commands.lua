-- commands: slash-command registry + basic commands. Names and aliases follow Claude Code /
-- Kimi Code (/help /exit /model /status /init /copy /export /config …); input starting with `/`
-- is routed here. Aliases resolve to their target and stay out of /help and completion.

return {
	name = "commands",
	provide = { "commands" },
	optional = { "llm" },
	config = {
		-- open the model picker without touching the input draft (Claude Code: Alt+P)
		model_picker_key = "<M-p>",
		-- switch to the next favorite model (`mare.o.favorite_models`), else the next recently
		-- used one, without opening the picker (SPEC §6.8)
		model_cycle_key = "<M-m>",
	},
	apply = function(ctx, cfg)
		-- name -> stack of definitions; disposing an override restores the previous command
		local stacks = {}
		local registry = setmetatable({}, {
			__index = function(_, name)
				local st = stacks[name]
				return st and st[#st] or nil
			end,
		})

		local commands = {}
		--- register(name, {description, run=function(args_string), complete=function(prefix) -> items})
		function commands.register(_, caller, name, def)
			def.name = name
			stacks[name] = stacks[name] or {}
			local st = stacks[name]
			table.insert(st, def)
			caller:on_dispose(function()
				local i = table.find(st, def)
				if i then
					table.remove(st, i)
				end
				if #st == 0 and stacks[name] == st then
					stacks[name] = nil
				end
			end)
		end
		--- alias(name, target): `/name` runs `/target` (hidden from listings)
		function commands.alias(self, caller, name, target)
			self.register(self, caller, name, {
				alias_of = target,
				description = "alias of /" .. target,
				run = function(args)
					local d = registry[target]
					if not d then
						error("unknown command /" .. target)
					end
					return d.run(args)
				end,
			})
		end
		function commands.get(_, _, name)
			return registry[name]
		end
		function commands.list(_, _)
			local out = {}
			for _, st in pairs(stacks) do
				local d = st[#st]
				if not d.alias_of then
					out[#out + 1] = d
				end
			end
			table.sort(out, function(a, b)
				return a.name < b.name
			end)
			return out
		end
		--- run("/name args") -> true if handled
		function commands.run(self, caller, line)
			local name, args = string.match(line, "^/([%w%-_:]+)%s*(.*)$")
			if not name then
				return false
			end
			local def = registry[name]
			if not def then
				ui.notify("Unknown command: /" .. name, "warning")
				return true
			end
			local ok, err = pcall(def.run, args)
			if not ok then
				ui.notify("/" .. name .. ": " .. tostring(err), "error")
			end
			return true
		end
		--- local_only(line) -> true when the command must only run from the TUI's own input
		--- (`def.local_only`, e.g. /lua): RPC `command.run` and peer connections refuse it
		function commands.local_only(_, _, line)
			local name = string.match(line or "", "^/([%w%-_:]+)")
			local def = name and registry[name]
			return def ~= nil and def.local_only == true
		end
		ctx:provide("commands", commands)

		-- route input
		ctx:on("input/submit", function(ev)
			local text = ev.text or ""
			if string.sub(text, 1, 1) == "/" and not string.find(string.sub(text, 1, 40), "^/%S*/") then
				ev.handled = commands.run(commands, ctx, text)
			end
		end, { priority = 100 })

		-- completion for "/..."
		ctx:on("input/complete", function(ev)
			local tok = ev.token or ""
			if ev.start ~= 0 or string.sub(tok, 1, 1) ~= "/" or ev.line_index ~= 0 then
				return nil
			end
			local items = {}
			for _, d in ipairs(commands.list(commands, ctx)) do
				if string.find("/" .. d.name, tok, 1, true) == 1 then
					-- `args` = grey hint ("[model]"); `auto_execute` defaults to true for commands
					-- without arguments: Enter runs them, otherwise Enter just completes
					local auto = d.auto_execute
					if auto == nil then
						auto = d.args == nil
					end
					items[#items + 1] = {
						icon = ui.icon("command"),
						style = "MareAccent",
						label = "/" .. d.name,
						insert = "/" .. d.name .. " ",
						detail = d.description,
						hint = d.args,
						auto_execute = auto,
					}
				end
			end
			return items
		end)

		-- path completion for arguments (Tab): ./x, ../x, ~/x, /x, dir/x
		ctx:on("input/complete", function(ev)
			local tok = ev.token or ""
			if ev.start == 0 and ev.line_index == 0 then
				return nil
			end
			if not (string.find(tok, "/", 1, true) or string.find(tok, "^~") or string.find(tok, "^%.")) then
				return nil
			end
			if string.sub(tok, 1, 1) == "@" then
				return nil -- file-ref owns @mentions
			end
			local dir, base = string.match(tok, "^(.*/)([^/]*)$")
			if not dir then
				dir, base = "", tok
			end
			local list_dir = dir == "" and "." or dir
			if string.sub(list_dir, 1, 1) == "~" then
				list_dir = (os.getenv("HOME") or "") .. string.sub(list_dir, 2)
			end
			local items = {}
			for _, e in ipairs(mare.fs.list(list_dir)) do
				if
					string.sub(e.name, 1, #base) == base
					and (string.sub(base, 1, 1) == "." or string.sub(e.name, 1, 1) ~= ".")
				then
					local p = dir .. e.name .. (e.kind == "dir" and "/" or "")
					items[#items + 1] = { label = p, insert = p, icon = ui.file_icon(p), style = ui.filetype_style(p) }
					if #items >= 50 then
						break
					end
				end
			end
			return #items > 0 and items or nil
		end)

		local reg = function(n, d)
			commands.register(commands, ctx, n, d)
		end
		local alias = function(n, target)
			commands.alias(commands, ctx, n, target)
		end
		--- aliases of a command (for /help)
		local function aliases_of(name)
			local out = {}
			for n, st in pairs(stacks) do
				local d = st[#st]
				if d.alias_of == name then
					out[#out + 1] = "/" .. n
				end
			end
			table.sort(out)
			return out
		end

		reg("help", {
			description = "Show commands and keyboard shortcuts",
			run = function()
				local lines = { ui.Line({ ui.Span("Commands"):hl("MareHeading") }) }
				for _, d in ipairs(commands.list(commands, ctx)) do
					local al = aliases_of(d.name)
					lines[#lines + 1] = ui.Line({
						ui.Span(("/%-14s"):format(d.name)):hl("MareAccent"),
						ui.Span(d.description or ""):hl("MareMuted"),
						ui.Span(#al > 0 and ("  (" .. table.concat(al, ", ") .. ")") or ""):hl("MareDim"),
					})
				end
				lines[#lines + 1] = ui.Gap()
				lines[#lines + 1] = ui.Line({ ui.Span("Shortcuts"):hl("MareHeading") })
				for _, k in ipairs(mare.keymap.list()) do
					lines[#lines + 1] = ui.Line({
						ui.Span(("%-16s"):format(k.key)):hl("MareAccent"),
						ui.Span(k.desc or ""):hl("MareMuted"),
					})
				end
				lines[#lines + 1] = ui.Line({
					ui.Span(("%-16s"):format("!")):hl("MareAccent"),
					ui.Span("bash mode: run a shell command (!! keeps it out of context)"):hl("MareMuted"),
				})
				lines[#lines + 1] = ui.Line({
					ui.Span(("%-16s"):format("@")):hl("MareAccent"),
					ui.Span("mention a file"):hl("MareMuted"),
				})
				ui.overlay("Help", ui.Lines(lines))
			end,
		})
		alias("h", "help")
		alias("?", "help")

		reg("exit", {
			description = "Exit mare",
			run = function()
				ui.exit()
			end,
		})
		alias("quit", "exit")
		alias("q", "exit")

		-- /status: runtime state at a glance (Claude Code /status, Kimi /status)
		reg("status", {
			description = "Show version, model, session and working directory",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function()
				return require("commands.status")(ctx)
			end,
		})

		-- /init: generate AGENTS.md (Claude Code / Kimi Code)
		reg("init", {
			description = "Analyze the codebase and create or update AGENTS.md",
			run = function()
				local prompt = "Analyze this codebase and create (or update, if it exists) an AGENTS.md file at the "
					.. "repository root for future coding agents. Include: build, lint and test commands (and how to run "
					.. "a single test); a concise architecture overview (the big picture that needs several files to "
					.. "understand); code style and conventions actually used in the repo. Be concise; don't list every "
					.. "file or repeat obvious instructions. If AGENTS.md or CLAUDE.md exists, improve it instead."
				ctx:spawn(function()
					ctx:emit("input/submit", { text = prompt })
				end)
			end,
		})

		-- /copy lives in the built-in `copy` plugin (SPEC §6.5.2)

		-- /export [path]: the conversation as Markdown (Kimi /export-md, Claude Code /export)
		reg("export", {
			description = "Export the conversation as Markdown (/export [path])",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.export")(ctx, args)
			end,
		})
		alias("export-md", "export")

		-- /config: show the effective configuration (Kimi /settings, Claude Code /config)
		--- /config: every option with its value and where it came from (Neovim `:verbose set`)
		reg("config", {
			description = "Show options, their values and where each was set",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.config")(ctx, args)
			end,
		})
		alias("settings", "config")

		reg("model", {
			description = "Select model",
			args = "[provider/id]",
			auto_execute = true,
			complete = function(prefix)
				local out = {}
				for _, m in ipairs(ctx.llm:models()) do
					if string.find(m.ref, prefix, 1, true) then
						out[#out + 1] = { label = m.ref, insert = m.ref }
					end
				end
				return out
			end,
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.model")(ctx, args)
			end,
		})

		-- the picker is a popup over the input box, so the draft stays where it was (SPEC §6.8)
		if ctx.llm and cfg.model_picker_key and cfg.model_picker_key ~= "" then
			local h = mare.keymap.set("editor", cfg.model_picker_key, function()
				ctx:spawn(function()
					commands.run(commands, ctx, "/model")
				end)
			end, { desc = "select model (keeps the input)" })
			ctx:on_dispose(function()
				mare.keymap._remove(h)
			end)
		end

		-- cycle favorite (else recently used) models without the picker
		if ctx.llm and cfg.model_cycle_key and cfg.model_cycle_key ~= "" then
			local function cycle()
				local fav = (mare.o and mare.o.favorite_models) or mare.config.favorite_models
				local list = {}
				for _, ref in ipairs(type(fav) == "table" and #fav > 0 and fav or ctx.llm:recent()) do
					local m = ctx.llm:resolve(ref)
					if m and not table.find(list, m.ref) then
						list[#list + 1] = m.ref
					end
				end
				if #list < 2 then
					ui.notify(
						"No other model to switch to: /model picks one; `favorite_models` lists models to cycle",
						"info"
					)
					return
				end
				local cur = ctx.llm:current()
				local at = cur and table.find(list, cur.ref) or 0
				local nxt = list[at % #list + 1]
				ctx.llm:set_model(nxt)
				ui.notify(("Model: %s (%d/%d)"):format(nxt, table.find(list, nxt), #list))
			end
			local h = mare.keymap.set("editor", cfg.model_cycle_key, function()
				ctx:spawn(cycle)
			end, { desc = "next favorite / recent model" })
			ctx:on_dispose(function()
				mare.keymap._remove(h)
			end)
		end

		--- browse a filtered command list; Enter runs the selected command
		local function browse(title, filter)
			local list = {}
			for _, d in ipairs(commands.list(commands, ctx)) do
				if filter(d.name) then
					list[#list + 1] = d
				end
			end
			if #list == 0 then
				ui.notify(title .. ": nothing to show", "info")
				return
			end
			local items = {}
			for i, d in ipairs(list) do
				items[i] = { label = "/" .. d.name, detail = d.description }
			end
			local i = ui.select({ title = title .. " (type to filter, Enter runs)", items = items })
			if i then
				commands.run(commands, ctx, "/" .. list[i].name)
			end
		end

		reg("commands", {
			description = "Browse slash commands; Enter runs one",
			run = function()
				browse("Commands", function(n)
					return string.sub(n, 1, 6) ~= "skill:"
				end)
			end,
		})

		reg("skills", {
			description = "Browse skills; Enter loads one",
			run = function()
				browse("Skills", function(n)
					return string.sub(n, 1, 6) == "skill:"
				end)
			end,
		})

		local show_thinking = false
		reg("show-thinking", {
			description = "Toggle showing full thinking instead of “Thought for N s”",
			run = function(args)
				if args == "on" then
					show_thinking = true
				elseif args == "off" then
					show_thinking = false
				else
					show_thinking = not show_thinking
				end
				ui.flag("show_thinking", show_thinking)
				ui.notify("Thinking: " .. (show_thinking and "shown" or "folded"))
			end,
		})

		reg("thinking", {
			description = "Set reasoning effort (/thinking high)",
			run = function(args)
				local levels = ctx.llm.EFFORTS
				if args ~= "" then
					ctx.llm:set_effort(args)
					return
				end
				local cur = ctx.llm:raw_effort()
				local sel = table.find(levels, cur) or 4
				local i = ui.select({ title = "Reasoning effort", items = levels, selected = sel })
				if i then
					ctx.llm:set_effort(levels[i])
				end
			end,
		})
		commands.register(commands, ctx, "effort", {
			description = "Alias of /thinking",
			run = function(a)
				registry.thinking.run(a)
			end,
		})

		reg("reload", {
			description = "Reload plugins (/reload [plugin]) or the configuration (/reload config)",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.reload")(ctx, args)
			end,
		})

		ctx:on("reload/done", function(r)
			local parts = { ("Reloaded %d plugin(s)"):format(#(r.reloaded or {})) }
			if #(r.added or {}) > 0 then
				parts[#parts + 1] = "started " .. table.concat(r.added, ", ")
			end
			if #(r.removed or {}) > 0 then
				parts[#parts + 1] = "unloaded " .. table.concat(r.removed, ", ")
			end
			ui.notify(table.concat(parts, " · "), "success")
			for _, n in ipairs(r.notices or {}) do
				ui.notify(n, "warning")
			end
			for _, p in ipairs(ctx:problems()) do
				ui.notify(p, "warning")
			end
		end)

		reg("plugins", {
			description = "List plugins",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function()
				return require("commands.plugins")(ctx)
			end,
		})

		reg("hotkeys", {
			description = "Show key bindings",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function()
				return require("commands.hotkeys")(ctx)
			end,
		})

		reg("login", {
			description = "Log in to a provider (/login [provider])",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.login")(ctx, args)
			end,
		})

		reg("add-dir", {
			description = "Add a directory to the workspace (/add-dir <path>; no arg lists them)",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.add_dir")(ctx, args)
			end,
		})

		reg("debug", {
			description = "Show recent log lines and the latest crash report",
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function()
				return require("commands.debug")(ctx)
			end,
		})

		-- /logout [provider]: without one, a picker of the providers with stored credentials (pi);
		-- every credential of the provider goes (`openai`: the API key and the ChatGPT login),
		-- tokens revoked first (SPEC §3.3.2)
		reg("logout", {
			description = "Remove a provider's stored credentials (/logout [provider])",
			complete = function(prefix)
				local out = {}
				for _, n in ipairs(ctx.llm:logged_in()) do
					if n:find(prefix, 1, true) == 1 then
						out[#out + 1] = { label = n, insert = n }
					end
				end
				return out
			end,
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.logout")(ctx, args)
			end,
		})
	end,
}
