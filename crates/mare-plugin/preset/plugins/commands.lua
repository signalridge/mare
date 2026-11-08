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
			run = function()
				local m = ctx.llm and ctx.llm:current()
				local s = ctx.session and ctx.session:info() or {}
				local p = m and ctx.llm:provider(m.provider)
				local function row(k, v)
					return ui.Line({ ui.Span(("%-12s"):format(k)):hl("MareMuted"), tostring(v or "—") })
				end
				local dirs = mare.workspace and table.concat(mare.workspace.dirs(), ", ") or mare.cwd
				local lines = {
					row("version", "mare " .. mare.version),
					row("model", m and m.ref or "none (/login, /model)"),
					row("effort", ctx.llm and ctx.llm:effort() or nil),
					row("auth", p and p.auth_mode and p.auth_mode() or (p and "configured") or nil),
					row("session", (s.name and (s.name .. "  ") or "") .. (s.id or "")),
					row("file", s.path or "(not saved yet)"),
					row("directory", dirs),
					row("plugins", #ctx:plugins()),
				}
				-- every provider's login: method, account (masked), OAuth expiry, and sources that
				-- are set but overridden (SPEC §3.3.2; Codex login.rs:424-469)
				if ctx.llm and ctx.llm.status_lines then
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] = ui.Line({ ui.Span("Logins"):hl("MareTitle") })
					for _, l in ipairs(ctx.llm:status_lines()) do
						lines[#lines + 1] = ui.Line({
							ui.Span(l.text)
								:hl(l.warning and "MareWarning" or (l.logged_in and "MareText" or "MareMuted")),
						})
					end
				end
				ui.overlay("Status", ui.Lines(lines))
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
			run = function(args)
				local agent = ctx:service("agent")
				if not agent then
					return
				end
				ctx:spawn(function()
					local out = { "# mare session", "" }
					for _, m in ipairs(agent.messages(agent, ctx)) do
						local text = {}
						for _, b in ipairs(m.content or {}) do
							if b.type == "text" then
								text[#text + 1] = b.text
							elseif b.type == "tool_call" then
								text[#text + 1] = ("`%s(%s)`"):format(b.name, mare.json.encode(b.arguments or {}))
							end
						end
						local body = table.concat(text, "\n\n")
						if m.role == "user" then
							out[#out + 1] = "## User\n\n" .. body
						elseif m.role == "assistant" then
							out[#out + 1] = "## Assistant\n\n" .. body
						else
							out[#out + 1] = "<details><summary>"
								.. (m.tool_name or "tool")
								.. " result</summary>\n\n```\n"
								.. body
								.. "\n```\n</details>"
						end
						out[#out + 1] = ""
					end
					local path = args ~= "" and args or ("mare-session-" .. mare.date("%Y%m%d-%H%M%S") .. ".md")
					local ok, err = mare.fs.write(path, table.concat(out, "\n"))
					if ok then
						ui.notify("Exported to " .. path, "success")
					else
						ui.notify("Export failed: " .. tostring(err), "error")
					end
				end)
			end,
		})
		alias("export-md", "export")

		-- /config: show the effective configuration (Kimi /settings, Claude Code /config)
		--- /config: every option with its value and where it came from (Neovim `:verbose set`)
		reg("config", {
			description = "Show options, their values and where each was set",
			run = function(args)
				local C = mare.config or {}
				local sources = mare.config_sources()
				local function show(v)
					if v == nil then
						return "nil"
					end
					if type(v) == "table" then
						return mare.text.trunc_width(mare.json.encode(v), 48)
					end
					return tostring(v)
				end
				local function src(key)
					local s = sources[key]
					if not s then
						return "default"
					end
					return s.where and (s.layer .. "  " .. s.where) or s.layer
				end
				local lines = {
					ui.Line({ ui.Span(("%-24s %-30s %s"):format("option", "value", "source")):hl("MareDim") }),
				}
				local names = {}
				for k in pairs(mare.options or {}) do
					names[#names + 1] = k
				end
				table.sort(names)
				local filter = args ~= "" and args or nil
				for _, k in ipairs(names) do
					if not filter or string.find(k, filter, 1, true) then
						local v = C[k]
						if v == nil then
							v = mare.options[k].default
						end
						lines[#lines + 1] = ui.Line({
							ui.Span(("%-24s "):format(k)):hl("MareAccent"),
							ui.Span(("%-30s "):format(show(v))),
							ui.Span(src(k)):hl("MareMuted"),
						})
					end
				end
				-- plugin opts set by the user (plugins.<name>.<key>)
				local pkeys = {}
				for k in pairs(sources) do
					if string.find(k, "^plugins%.") then
						pkeys[#pkeys + 1] = k
					end
				end
				table.sort(pkeys)
				if #pkeys > 0 then
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] = ui.Line({ ui.Span("plugin opts"):hl("MareDim") })
					for _, k in ipairs(pkeys) do
						if not filter or string.find(k, filter, 1, true) then
							local _, name, opt = string.match(k, "^(plugins)%.([^%.]+)%.(.+)$")
							local v = C.plugins and C.plugins[name] and C.plugins[name][opt]
							lines[#lines + 1] = ui.Line({
								ui.Span(("%-24s "):format(k)):hl("MareAccent"),
								ui.Span(("%-30s "):format(show(v))),
								ui.Span(src(k)):hl("MareMuted"),
							})
						end
					end
				end
				local warns = mare.config_warnings()
				if #warns > 0 then
					lines[#lines + 1] = ui.Gap()
					for _, w in ipairs(warns) do
						lines[#lines + 1] = ui.Line({ ui.Span("! " .. w):hl("MareWarning") })
					end
				end
				lines[#lines + 1] = ui.Gap()
				lines[#lines + 1] = ui.Line({
					ui.Span("layers: default < state.json < user init.lua < project < env MARE_* < cli"):hl("MareHint"),
				})
				if filter or not (ui.connected and ui.connected()) then
					ui.overlay("Configuration", ui.Lines(lines))
					return
				end
				-- multi-pane overlay (SPEC §6.3.1): Options │ Plugin opts │ Warnings, preview on the
				-- right; Enter edits a string / number / boolean option for this session
				local function preview(k, v, def, extra)
					local meta = function(key, val)
						return ui.Paragraph(ui.Line({ ui.Span(("%-8s"):format(key)):hl("MareDim"), ui.Span(val) }))
					end
					local pv = {
						ui.Line({ ui.Span(k):hl("MareTitle") }),
						ui.Gap(1),
						meta("value", type(v) == "table" and mare.json.encode(v) or tostring(v)),
						meta("source", src(k)),
					}
					if def and def.default ~= nil then
						pv[#pv + 1] = meta("default", tostring(def.default))
					end
					if def and def.type then
						pv[#pv + 1] = meta("type", def.type)
					end
					if def and def.desc then
						pv[#pv + 1] = ui.Gap(1)
						pv[#pv + 1] = ui.Paragraph(ui.Line({ ui.Span(def.desc):hl("MareMuted") }))
					end
					if extra then
						pv[#pv + 1] = ui.Gap(1)
						pv[#pv + 1] = ui.Line({ ui.Span(extra):hl("MareHint") })
					end
					return ui.Lines(pv)
				end
				local opt_items = {}
				for _, k in ipairs(names) do
					local v = C[k]
					local def = mare.options[k]
					if v == nil then
						v = def.default
					end
					local editable = def.type == "string" or def.type == "number" or def.type == "boolean"
					opt_items[#opt_items + 1] = {
						label = ("%-14s"):format(k),
						detail = show(v),
						preview = preview(k, v, def, editable and "Enter: change for this session" or nil),
					}
				end
				local plug_items = {}
				for _, k in ipairs(pkeys) do
					local _, name, opt = string.match(k, "^(plugins)%.([^%.]+)%.(.+)$")
					local v = C.plugins and C.plugins[name] and C.plugins[name][opt]
					plug_items[#plug_items + 1] = { label = k, detail = show(v), preview = preview(k, v) }
				end
				local warn_items = {}
				for _, w in ipairs(warns) do
					warn_items[#warn_items + 1] = { label = w }
				end
				local tabs = { { name = "Options", items = opt_items } }
				if #plug_items > 0 then
					tabs[#tabs + 1] = { name = "Plugin opts", items = plug_items }
				end
				if #warn_items > 0 then
					tabs[#tabs + 1] = { name = "Warnings (" .. #warn_items .. ")", items = warn_items }
				end
				local i, tab = ui.select({ title = "Configuration", tabs = tabs })
				if not i or tab ~= 1 then
					return
				end
				local k = names[i]
				local def = mare.options[k] or {}
				if def.type ~= "string" and def.type ~= "number" and def.type ~= "boolean" then
					return
				end
				local cur = C[k]
				if cur == nil then
					cur = def.default
				end
				local text = ui.input({ title = k .. " (now: " .. tostring(cur) .. ")", placeholder = def.desc or "" })
				if text == nil or text == "" then
					return
				end
				local val = text
				if def.type == "number" then
					val = tonumber(text)
				elseif def.type == "boolean" then
					val = text == "true" or text == "yes" or text == "1"
				end
				if val ~= nil then
					mare.o[k] = val
					ui.notify(("%s = %s"):format(k, tostring(val)), "info")
				end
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
			run = function(args)
				local models = ctx.llm:models()
				local filter = nil
				if args ~= "" then
					-- an exact ref or an alias switches directly; anything else opens the picker filtered
					for _, m in ipairs(models) do
						if m.ref == args or m.id == args then
							ctx.llm:set_model(m.ref)
							ui.notify("Model: " .. m.ref)
							return
						end
					end
					local target = ctx.llm.alias_target and ctx.llm:alias_target(args)
					if target and ctx.llm:resolve(target) then
						local m = ctx.llm:set_model(target)
						ui.notify(("Model: %s (alias %s)"):format(m.ref, args))
						return
					end
					filter = args
				end
				-- opening /model refreshes stale lists of the providers with credentials, in the
				-- background (SPEC §3.3.2); the picker shows what is known now
				if ctx.llm.refresh_catalog then
					ctx:spawn(function()
						ctx.llm:refresh_catalog({ configured = true, on_open = true })
					end)
				end
				-- only providers with credentials are offered; the rest are one group marked
				-- "needs login" (SPEC §3.3.2)
				local usable = {}
				local function can_use(prov)
					if usable[prov] == nil then
						local p = ctx.llm:provider(prov)
						usable[prov] = not p or p.no_key == true or not p.is_configured or p.is_configured() == true
					end
					return usable[prov]
				end
				-- decided before sorting: the check may yield (a comparator can't)
				for _, m in ipairs(models) do
					can_use(m.provider)
				end
				table.sort(models, function(a, b)
					local ua, ub = usable[a.provider], usable[b.provider]
					if ua ~= ub then
						return ua
					end
					if a.provider ~= b.provider then
						return a.provider < b.provider
					end
					return a.id < b.id
				end)
				local cur = ctx.llm:current()
				local items, sel = {}, 1
				for i, m in ipairs(models) do
					local parts = { m.name or m.id }
					if m.context_window then
						parts[#parts + 1] = ("%dk context"):format(m.context_window // 1000)
					end
					if m.reasoning and m.efforts then
						parts[#parts + 1] = table.concat(m.efforts, "/")
					end
					local is_cur = cur and m.ref == cur.ref
					-- preview pane (multi-pane overlay, SPEC §6.3.1)
					local function meta(k, v)
						return ui.Line({ ui.Span(("%-10s"):format(k)):hl("MareDim"), ui.Span(tostring(v)) })
					end
					local pv = {
						ui.Line({ ui.Span(m.name or m.id):hl("MareTitle") }),
						ui.Gap(1),
						meta("provider", m.provider or "?"),
						meta("id", m.id or "?"),
					}
					if m.context_window then
						pv[#pv + 1] = meta("context", ("%dk tokens"):format(m.context_window // 1000))
					end
					if m.max_output then
						pv[#pv + 1] = meta("output", ("%dk tokens"):format(m.max_output // 1000))
					end
					pv[#pv + 1] = meta("reasoning", m.reasoning and table.concat(m.efforts or { "yes" }, "/") or "no")
					if m.input then
						pv[#pv + 1] = meta("input", type(m.input) == "table" and table.concat(m.input, ", ") or m.input)
					end
					if not can_use(m.provider) then
						local p = ctx.llm:provider(m.provider)
						parts = { p and p.login and ("needs login — /login " .. m.provider) or "not configured" }
					end
					items[i] = {
						label = (is_cur and "✓ " or "  ") .. m.ref,
						detail = table.concat(parts, " · "),
						preview = ui.Lines(pv),
					}
					if is_cur then
						sel = i
					end
				end
				local i = ui.select({
					title = "Select model (current: " .. (cur and cur.ref or "none") .. ")",
					items = items,
					selected = sel,
					filter = filter,
				})
				if i then
					local m = models[i]
					local mp = ctx.llm:provider(m.provider)
					if not can_use(m.provider) and mp and mp.login then
						-- picking a model of a provider without credentials logs in first
						local ok, err = pcall(ctx.llm.login, ctx.llm, m.provider)
						if not ok then
							ui.notify(("%s needs login: %s"):format(m.provider, tostring(err)), "error")
							return
						end
					end
					ctx.llm:set_model(m.ref)
				end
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
			run = function(args)
				if args == "config" and mare.reload_config then
					-- re-run init.lua, diff, reload only the affected plugins (SPEC §9.1)
					ctx:spawn(function()
						local ok, res = pcall(mare.reload_config)
						if not ok then
							ui.notify("Config reload failed: " .. tostring(res), "error")
							return
						end
						local changed = res.changed or {}
						ui.notify(
							#changed == 0 and "Config reloaded: no changes"
								or ("Config reloaded: %s changed; reloaded %s"):format(
									table.concat(changed, ", "),
									#(res.reloaded or {}) > 0 and table.concat(res.reloaded, ", ") or "no plugins"
								),
							"success"
						)
						for _, w in ipairs(res.warnings or {}) do
							ui.notify(w, "warning")
						end
					end)
					return
				end
				local name = args ~= "" and args or nil
				if not name and mare.reload then
					-- full reload (SPEC §3.3): init.lua again, new packages installed and loaded,
					-- removed ones unloaded, packages' config() again; reported by `reload/done`
					-- (this plugin is reloaded too, so the new instance shows the summary)
					ctx:spawn(function()
						local ok, err = pcall(mare.reload)
						if not ok then
							ui.notify("Reload failed: " .. tostring(err), "error")
						end
					end)
					return
				end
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
					if args ~= "" then
						ui.notify("No login for " .. args, "error")
					end
					return
				end
				ctx:spawn(function()
					-- llm.login: the provider's flow, then a catalogue refresh (SPEC §3.3.2)
					local ok, err = pcall(ctx.llm.login, ctx.llm, p.name)
					if ok then
						ui.notify("Logged in to " .. p.name, "success")
					else
						ui.notify(
							"Login failed: "
								.. tostring(type(err) == "table" and (err.message or mare.json.encode(err)) or err),
							"error"
						)
					end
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
			run = function(args)
				local name = args ~= "" and args or nil
				if not name then
					local list = ctx.llm:logged_in()
					if #list == 0 then
						ui.notify("Not logged in to any provider (nothing stored in auth.json)", "info")
						return
					end
					local items = {}
					for i, n in ipairs(list) do
						local p = ctx.llm:provider(n)
						items[i] = { label = n, detail = p and p.label or nil }
					end
					local i = ui.select({ title = "Log out of", items = items })
					name = i and list[i]
					if not name then
						return
					end
				end
				ctx:spawn(function()
					local ok, res = pcall(ctx.llm.logout, ctx.llm, name)
					if not ok then
						ui.notify("Logout failed: " .. tostring(res), "error")
						return
					end
					for _, w in ipairs(res.warnings) do
						ui.notify(w, "warning")
					end
					if #res.removed == 0 then
						ui.notify(name .. ": nothing stored to remove", "info")
					else
						ui.notify(("Logged out of %s (%s)"):format(name, table.concat(res.removed, ", ")), "success")
					end
					if #res.kept > 0 then
						ui.notify(
							("%s is still configured by %s — remove it there"):format(
								name,
								table.concat(res.kept, ", ")
							),
							"warning"
						)
					end
				end)
			end,
		})
	end,
}
