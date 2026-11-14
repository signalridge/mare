-- commands: slash-command registry + basic commands. Names and aliases follow Claude Code /
-- Kimi Code (/help /exit /model /status /init /copy /export /config …); input starting with `/`
-- is routed here. Aliases resolve to their target and stay out of /help and completion.

return {
	name = "commands",
	provide = { "commands" },
	optional = { "llm", "theme" },
	config = {
		-- open the model picker without touching the input draft (Claude Code: Alt+P)
		model_picker_key = "<M-p>",
		-- switch to the next favorite model (`mare.o.favorite_models`), else the next recently
		-- used one, without opening the picker (SPEC §6.8)
		model_cycle_key = "<M-m>",
		-- one supported reasoning-effort level down / up (Codex Alt+, / Alt+.)
		effort_down_key = "<M-,>",
		effort_up_key = "<M-.>",
		-- more model parameters on keys: { ["<M-v>"] = "verbosity" } cycles a `cycleable`
		-- parameter of the current model through its options (llm:cycle_param)
		param_cycle_keys = {},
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
		-- availability (Codex `available_during_task`, Kimi idle-only commands): one condition or
		-- a list of them, all of which must hold. "always" (the default) runs any time; "idle" is
		-- refused while a turn is running; "session" needs the session store (refused under
		-- --no-session, in a child agent and while session writes are failing — SPEC §5.1 /
		-- §3.6 part four); "main" is refused in a child agent. A refusal is a notice, never an error
		local AVAILABILITY = { always = true, idle = true, session = true, main = true }
		--- true while the agent runs a turn (the agent service is looked up lazily: no load-order edge)
		local function busy()
			local ok, a = pcall(ctx.inject, ctx, "agent")
			if not ok or not a then
				return false
			end
			local okb, b = pcall(a.busy, a)
			return okb and b == true
		end
		--- nil when the session store can be used, else why not ("without a saved session …")
		local function store_unavailable()
			local ok, s = pcall(ctx.inject, ctx, "session")
			if not ok or not s or not s.available then
				return "without a session store"
			end
			local oka, avail, why = pcall(s.available, s)
			if not oka then
				return "without a session store"
			end
			return (not avail) and (why or "without a session store") or nil
		end
		local function conditions(def)
			local a = def.availability
			if a == nil then
				return {}
			end
			return type(a) == "table" and a or { a }
		end
		--- nil when `def` may run now, else the reason (the notice and the completion use it)
		--- `running`: the busy state when the caller already has it
		local function refusal(def, running)
			for _, c in ipairs(conditions(def)) do
				if c == "idle" then
					if running == nil then
						running = busy()
					end
					if running then
						return "while a turn is running (Esc stops it)", "idle"
					end
				elseif c == "main" and mare.mode == "child" then
					return "in a child agent", "main"
				elseif c == "session" then
					local why = store_unavailable()
					if why then
						return why, "session"
					end
				end
			end
			return nil
		end
		local function refuse(name, def)
			local why = refusal(def)
			if why then
				local msg = ("/%s isn't available %s"):format(name, why)
				ui.notify(msg, "warning")
				return msg
			end
			return nil
		end
		local function has_extra_keys(t, skip)
			for k in pairs(t) do
				if not skip[k] then
					return true
				end
			end
			return false
		end
		local function normalize_result(res, extra)
			if res == nil then
				return { ok = true }
			end
			if res == false then
				return { ok = false, message = extra ~= nil and tostring(extra) or nil }
			end
			if res == true then
				if extra == nil then
					return { ok = true }
				end
				if type(extra) == "string" then
					return { ok = true, message = extra }
				end
				return { ok = true, result = extra }
			end
			if type(res) == "table" then
				local ok_val
				if res.ok ~= nil then
					ok_val = res.ok == true
				elseif res.kind == "error" then
					ok_val = false
				else
					ok_val = true
				end
				local msg
				if res.message ~= nil then
					msg = tostring(res.message)
				elseif res.error ~= nil then
					msg = tostring(res.error)
				elseif res.text ~= nil then
					msg = tostring(res.text)
				end
				local out = { ok = ok_val, message = msg }
				if res.ok == nil and res.kind == nil then
					out.result = res
				elseif has_extra_keys(res, { ok = true, kind = true, message = true, error = true, text = true }) then
					out.result = res
				end
				return out
			end
			if type(res) == "string" then
				return { ok = true, message = res }
			end
			return { ok = true, result = res }
		end
		--- register(name, {description, run=function(args_string), complete=function(prefix) -> items,
		---   availability = "always"|"idle"|"session"|"main" or a list of them})
		function commands.register(_, caller, name, def)
			local list = def.availability
			if list ~= nil and type(list) ~= "table" then
				list = { list }
			end
			for _, c in ipairs(list or {}) do
				if not AVAILABILITY[c] then
					error(
						('command /%s: availability must be "always", "idle", "session" or "main" (or a list), not %s'):format(
							name,
							tostring(c)
						),
						2
					)
				end
			end
			if type(list) == "table" and #list == 0 and next(list) ~= nil then
				error(("command /%s: availability must be a list of conditions"):format(name), 2)
			end
			def.name = name
			stacks[name] = stacks[name] or {}
			local st = stacks[name]
			table.insert(st, def)
			local function remove()
				local i = table.find(st, def)
				if not i then
					return false
				end
				table.remove(st, i)
				if #st == 0 and stacks[name] == st then
					stacks[name] = nil
				end
				return true
			end
			caller:on_dispose(remove)
			return remove
		end
		--- alias(name, target): `/name` runs `/target` (hidden from listings)
		function commands.alias(self, caller, name, target)
			self.register(self, caller, name, {
				alias_of = target,
				description = "alias of /" .. target,
				-- the target's availability applies (checked when the target runs)
				run = function(args)
					local d = registry[target]
					if not d then
						error("unknown command /" .. target)
					end
					local why = refuse(name, d)
					if why then
						return { ok = false, message = why }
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
		--- run("/name args") -> true if handled, plus settled result table when handled
		function commands.run(self, caller, line)
			local name, args = string.match(line, "^/([%w%-_:]+)(.*)$")
			if not name or not (args == "" or string.find(args, "^%s")) then
				return false
			end
			-- arguments never carry the surrounding blanks (a trailing space after a completion,
			-- a pasted newline): `/thinking high ` is `/thinking high`
			args = string.match(args, "^%s*(.-)%s*$")
			local def = registry[name]
			if not def then
				local msg = "Unknown command: /" .. name
				ui.notify(msg, "warning")
				return true, { ok = false, message = msg }
			end
			local why = refuse(name, def)
			if why then
				return true, { ok = false, message = why }
			end
			local ok, res, extra = pcall(def.run, args)
			if not ok then
				local msg = "/" .. name .. ": " .. tostring(res)
				ui.notify(msg, "error")
				return true, { ok = false, message = msg }
			end
			return true, normalize_result(res, extra)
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
				local handled, res = commands.run(commands, ctx, text)
				ev.handled = handled
				if res ~= nil then
					ev.result = res
				end
			end
		end, { priority = 100 })

		-- completion for "/..."
		ctx:on("input/complete", function(ev)
			local tok = ev.token or ""
			if ev.start ~= 0 or string.sub(tok, 1, 1) ~= "/" or ev.line_index ~= 0 then
				return nil
			end
			local items = {}
			local running = busy()
			for _, d in ipairs(commands.list(commands, ctx)) do
				if string.find("/" .. d.name, tok, 1, true) == 1 then
					-- `args` = grey hint ("[model]"); `auto_execute` defaults to true for commands
					-- without arguments: Enter runs them, otherwise Enter just completes
					local auto = d.auto_execute
					if auto == nil then
						auto = d.args == nil
					end
					local _, blocked = refusal(d, running)
					local detail = d.description
					if blocked == "idle" then
						detail = (d.description or "") .. " (after this turn)"
					elseif blocked then
						detail = (d.description or "") .. " (unavailable here)"
					end
					items[#items + 1] = {
						icon = ui.icon("command"),
						style = blocked and "MareDim" or "MareAccent",
						label = "/" .. d.name,
						insert = "/" .. d.name .. " ",
						detail = detail,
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
			for _, e in ipairs(mare.fs.list(list_dir) or {}) do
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
				---@type mare.Node[]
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
				-- the bindings with their descriptions, the editor's own keys and the prefixes
				for _, l in ipairs(require("commands.keys").lines(16)) do
					lines[#lines + 1] = l
				end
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
		-- /permissions = /permission (Claude Code's name), when the permissions plugin has one
		ctx:on("app/ready", function()
			if registry.permission and not registry.permissions then
				alias("permissions", "permission")
			end
		end)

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
			availability = "idle",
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
				mare.keymap.remove(h)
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
				mare.keymap.remove(h)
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
			description = "Set reasoning effort (/thinking [level] [--session]; lists the model's levels)",
			args = "[level]",
			auto_execute = true,
			complete = function(prefix)
				local out = {}
				local m = ctx.llm and ctx.llm:current()
				for _, e in ipairs(require("commands.effort").levels(m, ctx.llm) or {}) do
					if string.find(e, prefix, 1, true) == 1 then
						out[#out + 1] = { label = e, insert = e }
					end
				end
				return out
			end,
			-- the implementation loads on first use (SPEC §3.2.1: entry layer + lua/)
			run = function(args)
				return require("commands.thinking")(ctx, args)
			end,
		})
		alias("effort", "thinking")

		-- Alt+, / Alt+.: one supported effort level down / up (Codex)
		if ctx.llm then
			for _, k in ipairs({ { cfg.effort_down_key, -1, "lower" }, { cfg.effort_up_key, 1, "raise" } }) do
				if k[1] and k[1] ~= "" then
					local h = mare.keymap.set("editor", k[1], function()
						ctx:spawn(function()
							require("commands.effort").step(ctx, k[2])
						end)
					end, { desc = k[3] .. " reasoning effort (the model's levels)" })
					ctx:on_dispose(function()
						mare.keymap.remove(h)
					end)
				end
			end
			for key, param in pairs(cfg.param_cycle_keys or {}) do
				if type(key) == "string" and key ~= "" and type(param) == "string" then
					local h = mare.keymap.set("editor", key, function()
						ctx:spawn(function()
							local v, err = ctx.llm:cycle_param(param, 1)
							if v == nil then
								ui.notify(tostring(err), "info")
							else
								ui.notify(("%s: %s"):format(param, tostring(v)))
							end
						end)
					end, { desc = "cycle the model's " .. param .. " parameter" })
					ctx:on_dispose(function()
						mare.keymap.remove(h)
					end)
				end
			end
			-- per-model effort: a switch restores the level remembered for the model, or says
			-- when the current one is adjusted (never a silent clamp)
			ctx:on_local("llm/model-changed", function(ev)
				if type(ev) == "table" and ev.model then
					require("commands.effort").on_model_changed(ctx, ev.model)
				end
			end)
		end

		-- /doctor in the TUI: the same checks as `mare doctor` (the `doctor` event), as an overlay
		reg("doctor", {
			description = "Check the installation, credentials, plugins and MCP servers",
			run = function()
				ctx:spawn(function()
					require("commands.doctor")(ctx)
				end)
			end,
		})

		reg("theme", {
			description = "Pick the theme flavor (auto / dark / light / installed flavors)",
			args = "[flavor]",
			auto_execute = true,
			run = function(args)
				ctx:spawn(function()
					require("commands.theme")(ctx, args)
				end)
			end,
		})

		reg("terminal-setup", {
			description = "Check this terminal's keys (Shift+Enter, Alt+Enter) and show how to fix them",
			run = function()
				require("commands.terminal_setup")(ctx)
			end,
		})

		reg("memory", {
			description = "Show the instruction files (AGENTS.md) in effect; /memory add [--user] <text>",
			args = "[add [--user] <text>]",
			auto_execute = true,
			run = function(args)
				ctx:spawn(function()
					require("commands.memory")(ctx, args)
				end)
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
			-- the notices name what still fails, one short line each (tracebacks: /plugins, doctor)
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
