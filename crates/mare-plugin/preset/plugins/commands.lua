-- commands: slash-command registry + basic commands (/model /thinking /reload /hotkeys /quit
-- /help /login /logout /plugins). Input starting with `/` is routed here.

return {
	name = "commands",
	provide = { "commands" },
	optional = { "llm" },
	apply = function(ctx)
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
		function commands.get(_, _, name)
			return registry[name]
		end
		function commands.list(_, _)
			local out = {}
			for _, st in pairs(stacks) do
				local d = st[#st]
				out[#out + 1] = d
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
					items[#items + 1] = { label = "/" .. d.name, insert = "/" .. d.name .. " ", detail = d.description }
				end
			end
			return items
		end)

		local reg = function(n, d)
			commands.register(commands, ctx, n, d)
		end

		reg("help", {
			description = "List commands",
			run = function()
				local lines = {}
				for _, d in ipairs(commands.list(commands, ctx)) do
					lines[#lines + 1] = ui.Line({
						ui.Span(("/%-12s"):format(d.name)):hl("MareAccent"),
						"  ",
						ui.Span(d.description or ""):hl("MareMuted"),
					})
				end
				ui.overlay("Commands", ui.Lines(lines))
			end,
		})

		reg("quit", {
			description = "Exit mare",
			run = function()
				ui.exit()
			end,
		})
		reg("exit", {
			description = "Exit mare",
			run = function()
				ui.exit()
			end,
		})

		reg("model", {
			description = "Select model (/model provider/id)",
			complete = function(prefix)
				local out = {}
				for _, m in ipairs(ctx.llm:models()) do
					if string.find(m.ref, prefix, 1, true) then
						out[#out + 1] = { label = m.ref, insert = m.ref }
					end
				end
				return out
			end,
			run = function(args)
				if args ~= "" then
					local m = ctx.llm:set_model(args)
					ui.notify("Model: " .. m.ref)
					return
				end
				local models = ctx.llm:models()
				local cur = ctx.llm:current()
				local items, sel = {}, 1
				for i, m in ipairs(models) do
					local ctxk = m.context_window and (" · %dk ctx"):format(math.floor(m.context_window / 1000)) or ""
					items[i] = { label = m.ref, detail = (m.name or "") .. ctxk }
					if cur and m.ref == cur.ref then
						sel = i
					end
				end
				local i = ui.select({ title = "Select model", items = items, selected = sel })
				if i then
					ctx.llm:set_model(models[i].ref)
				end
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
			description = "Reload plugins (/reload [plugin])",
			run = function(args)
				local name = args ~= "" and args or nil
				ctx:spawn(function()
					local ok, res = pcall(function()
						return ctx:reload(name)
					end)
					if ok then
						ui.notify(("Reloaded %d plugin(s)"):format(#res))
					else
						ui.notify("Reload failed: " .. tostring(res), "error")
					end
					for _, p in ipairs(ctx:problems()) do
						ui.notify(p, "warning")
					end
				end)
			end,
		})

		reg("plugins", {
			description = "List plugins",
			run = function()
				local lines = {}
				for _, p in ipairs(ctx:plugins()) do
					lines[#lines + 1] = ui.Line({
						ui.Span(p.active and "● " or "○ "):hl(p.active and "MareSuccess" or "MareDim"),
						ui.Span(("%-24s"):format(p.name)),
						ui.Span(p.origin):hl("MareMuted"),
					})
				end
				for _, pr in ipairs(ctx:problems()) do
					lines[#lines + 1] = ui.Line({ ui.Span("! " .. pr):hl("MareWarning") })
				end
				ui.overlay("Plugins", ui.Lines(lines))
			end,
		})

		reg("hotkeys", {
			description = "Show key bindings",
			run = function()
				local lines = {}
				for _, k in ipairs(mare.keymap.list()) do
					lines[#lines + 1] = ui.Line({
						ui.Span(("%-14s"):format(k.key)):hl("MareAccent"),
						ui.Span(k.desc or ""):hl("MareMuted"),
					})
				end
				lines[#lines + 1] = ui.Gap()
				lines[#lines + 1] = ui.Line({
					ui.Span('Change in init.lua: mare.keymap.set("editor", "<C-o>", "transcript")'):hl("MareDim"),
				})
				ui.overlay("Key bindings", ui.Lines(lines))
			end,
		})

		reg("login", {
			description = "Log in to a provider (/login [provider])",
			run = function(args)
				local list = {}
				for _, p in ipairs(ctx.llm:providers()) do
					if p.login then
						list[#list + 1] = p
					end
				end
				local p
				if args ~= "" then
					for _, x in ipairs(list) do
						if x.name == args then
							p = x
						end
					end
				else
					local items = {}
					for i, x in ipairs(list) do
						items[i] = { label = x.name, detail = x.login_label }
					end
					local i = ui.select({ title = "Log in to", items = items })
					p = i and list[i]
				end
				if not p then
					return
				end
				ctx:spawn(function()
					local ok, err = pcall(p.login)
					if ok then
						ui.notify("Logged in to " .. p.name, "success")
					else
						ui.notify("Login failed: " .. tostring(err), "error")
					end
					ctx:emit("llm/providers-changed")
				end)
			end,
		})

		reg("add-dir", {
			description = "Add a directory to the workspace (/add-dir <path>; no arg lists them)",
			run = function(args)
				if not mare.workspace then
					error("workspace support is not available")
				end
				if args == "" then
					ui.overlay(
						"Workspace",
						ui.Lines((function()
							local out = {}
							for _, d in ipairs(mare.workspace.dirs()) do
								out[#out + 1] = ui.Line({ ui.Span(d) })
							end
							return out
						end)())
					)
					return
				end
				local p = mare.fs.resolve(args)
				local st = mare.fs.stat(p)
				if not st or st.kind ~= "dir" then
					error("not a directory: " .. args)
				end
				mare.workspace.add(p)
				ctx:emit("workspace/changed", { dirs = mare.workspace.dirs() })
				ui.notify("Added to workspace: " .. p, "success")
			end,
		})

		reg("debug", {
			description = "Show recent log lines and the latest crash report",
			run = function()
				local lines = {}
				local log = mare.fs.read(mare.paths.state .. "/log/mare.log") or ""
				local all = mare.text.split_lines(log)
				local from = math.max(1, #all - 99)
				lines[#lines + 1] =
					ui.Line({ ui.Span("log: " .. mare.paths.state .. "/log/mare.log"):hl("MareAccent") })
				for i = from, #all do
					lines[#lines + 1] = ui.Line({ ui.Span(all[i]):hl("MareMuted") })
				end
				local crashes = {}
				for _, e in ipairs(mare.fs.list(mare.paths.state .. "/log")) do
					if string.match(e.name, "^crash") then
						crashes[#crashes + 1] = e.name
					end
				end
				table.sort(crashes)
				if #crashes > 0 then
					local last = crashes[#crashes]
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] = ui.Line({
						ui.Span(("latest crash report (%d total): %s"):format(#crashes, last)):hl("MareError"),
					})
					local body = mare.fs.read(mare.paths.state .. "/log/" .. last) or ""
					local bl = mare.text.split_lines(body)
					for i = 1, math.min(40, #bl) do
						lines[#lines + 1] = ui.Line({ ui.Span(bl[i]):hl("MareMuted") })
					end
				else
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] = ui.Line({ ui.Span("no crash reports"):hl("MareDim") })
				end
				ui.overlay("Debug", ui.Lines(lines))
			end,
		})

		reg("logout", {
			description = "Remove stored credentials (/logout provider)",
			run = function(args)
				if args == "" then
					error("usage: /logout <provider>")
				end
				ctx.llm:auth_set(args, nil)
				ui.notify("Logged out of " .. args)
			end,
		})
	end,
}
