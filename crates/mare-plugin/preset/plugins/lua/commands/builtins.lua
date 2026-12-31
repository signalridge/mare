-- commands.builtins: built-in slash command registrations;
-- part of the `commands` plugin (plugins/commands.lua).
local T = mare.i18n.bind("commands")
local M = {}

local function aliases_of(stacks, name)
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

-- local helper keeps the `alias(commands, "x", "y")` / `alias("x", "y")` convention cleanly shared
local function bind_alias(commands, n, target)
	commands:register(n, { alias_of = target })
end

local function browse(commands, registry, run_local, title, filter)
	local list = {}
	for _, d in ipairs(commands:list().data) do
		if filter(d.name) then
			list[#list + 1] = d
		end
	end
	if #list == 0 then
		ui.notify(T("{title}: nothing to show", { title = title }), "info")
		return
	end
	---@type mare.SelectItem[]
	local items = {}
	for i, d in ipairs(list) do
		local raw = registry and registry[d.name] and registry[d.name].description or nil
		items[i] = {
			label = "/" .. d.name,
			detail = d.description,
			search = raw and raw ~= d.description and raw or nil,
		}
	end
	local i = ui.select({ title = T("{title} (type to filter, Enter runs)", { title = title }), items = items })
	if i then
		local line = "/" .. list[i].name
		if mare.mode == "tui" and run_local then
			run_local(line)
		else
			local ok, err = pcall(commands.run, commands, line)
			if not ok and err ~= nil and not (type(err) == "table" and err.code == "commands.command_unavailable") then
				ui.notify(tostring(err), "warning")
			end
		end
	end
end

local function register_core(ctx, commands, stacks, registry)
	local function reg(n, d)
		commands:register(n, d)
	end
	local function alias(n, target)
		bind_alias(commands, n, target)
	end

	reg("help", {
		description = "Show commands and keyboard shortcuts",
		run = function()
			local connected = ui.connected and ui.connected()
			local entries
			if connected then
				entries = commands:list().data
			else
				entries = commands:list({ available = true }).data
			end
			local text_lines = { "Commands" }
			---@type mare.Node[]
			local lines = { ui.Line({ ui.Span(T("Commands")):hl("MareHeading") }) }
			local rows = {}
			local max_text_w, max_tui_w = 0, 0
			for _, d in ipairs(entries) do
				local al = aliases_of(stacks, d.name)
				local alias_suffix = #al > 0 and ("  (" .. table.concat(al, ", ") .. ")") or ""
				local args_suffix = (not connected and d.args and d.args ~= "") and (" " .. d.args) or ""
				local tui_cmd = "/" .. d.name
				local text_cmd = tui_cmd .. args_suffix
				max_tui_w = math.max(max_tui_w, mare.text.width(tui_cmd))
				max_text_w = math.max(max_text_w, mare.text.width(text_cmd))
				rows[#rows + 1] = {
					tui_cmd = tui_cmd,
					text_cmd = text_cmd,
					desc = d.description or "",
					alias_suffix = alias_suffix,
				}
			end
			local text_col = math.max(16, max_text_w + 2)
			local tui_col = math.max(16, max_tui_w + 2)
			local function pad_col(s, col_w)
				local w = mare.text.width(s)
				return s .. string.rep(" ", math.max(2, col_w - w))
			end
			for _, row in ipairs(rows) do
				text_lines[#text_lines + 1] = pad_col(row.text_cmd, text_col) .. row.desc .. row.alias_suffix
				if connected then
					lines[#lines + 1] = ui.Line({
						ui.Span(pad_col(row.tui_cmd, tui_col)):hl("MareAccent"),
						ui.Span(row.desc):hl("MareMuted"),
						ui.Span(row.alias_suffix):hl("MareDim"),
					})
				end
			end
			if connected then
				lines[#lines + 1] = ui.Gap()
				for _, l in ipairs(require("commands.keys").lines(16)) do
					lines[#lines + 1] = l
				end
				ui.overlay(T("Help"), ui.Lines(lines))
			end
			return table.concat(text_lines, "\n")
		end,
	})
	alias("h", "help")
	alias("?", "help")

	reg("exit", {
		description = "Exit mare",
		acp_args = false,
		run = function()
			ui.exit()
		end,
	})
	alias("quit", "exit")
	alias("q", "exit")

	if mare.ui.detachable and mare.ui.detachable() then
		commands:register("detach", {
			description = "Move this session to the background (reattach with mare bg attach)",
			availability = "tui",
			acp_args = false,
			run = function()
				local ok, err = mare.ui.detach_terminal()
				if not ok then
					local ui_msg = T("Could not detach: {err}", { err = tostring(err) })
					if ui.connected and ui.connected() then
						ui.notify(ui_msg, "error")
						return { ok = false }
					end
					error("Could not detach: " .. tostring(err), 0)
				end
			end,
		})
	end

	-- /permissions = /permission. Registered now, not on app/ready (a reload
	-- of commands gets no replay of it): hidden from listings like every alias, it reaches
	-- /permission when the permissions plugin has one, and a plugin's own /permissions shadows it
	alias("permissions", "permission")

	reg("status", {
		description = "Show version, model, session and working directory",
		run = function()
			return require("commands.status")(ctx)
		end,
	})

	reg("init", {
		description = "Analyze the codebase and create or update AGENTS.md",
		availability = "idle",
		acp_args = false,
		run = function()
			local prompt = "Analyze this codebase and create (or update, if it exists) an AGENTS.md file at the "
				.. "repository root for future coding agents. Include: build, lint and test commands (and how to run "
				.. "a single test); a concise architecture overview (the big picture that needs several files to "
				.. "understand); code style and conventions actually used in the repo. Be concise; don't list every "
				.. "file or repeat obvious instructions. If AGENTS.md or CLAUDE.md exists, improve it instead."
			ctx:spawn(function()
				ctx.bus:emit("input/submit", { text = prompt })
			end)
		end,
	})

	reg("export", {
		args = "[path]",
		auto_execute = true,
		description = "Export the conversation as Markdown (/export [path])",
		run = function(args)
			return require("commands.export")(ctx, args)
		end,
	})
	alias("export-md", "export")

	reg("config", {
		description = "Show options, their values and where each was set",
		args = "[filter]",
		auto_execute = true,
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
			for _, m in ipairs(ctx:get("llm"):models()) do
				if string.find(m.ref, prefix, 1, true) then
					out[#out + 1] = { label = m.ref, insert = m.ref }
				end
			end
			return out
		end,
		run = function(args)
			return require("commands.model")(ctx, args)
		end,
	})
end

local function register_browse_and_reasoning(ctx, commands, registry, run_local)
	local function reg(n, d)
		commands:register(n, d)
	end

	reg("commands", {
		description = "Browse slash commands; Enter runs one",
		availability = "tui",
		acp_args = false,
		run = function()
			browse(commands, registry, run_local, T("Commands"), function(n)
				return string.sub(n, 1, 6) ~= "skill:"
			end)
		end,
	})

	reg("skills", {
		description = "Browse skills; Enter loads one",
		availability = "tui",
		acp_args = false,
		run = function()
			browse(commands, registry, run_local, T("Skills"), function(n)
				return string.sub(n, 1, 6) == "skill:"
			end)
		end,
	})

	local show_reasoning = false
	reg("show-reasoning", {
		args = "[on|off]",
		auto_execute = true,
		description = "Toggle showing full reasoning instead of “Thought for N s”",
		availability = "tui",
		acp_args = false,
		run = function(args)
			if args == "on" then
				show_reasoning = true
			elseif args == "off" then
				show_reasoning = false
			else
				show_reasoning = not show_reasoning
			end
			ui.flag("show_reasoning", show_reasoning)
			ui.notify(T("Reasoning: {state}", { state = show_reasoning and T("shown") or T("folded") }))
		end,
	})

	reg("tui", {
		args = "[fullscreen|inline]",
		auto_execute = true,
		description = "Switch between the fullscreen and the inline TUI for this session",
		availability = "tui",
		acp_args = false,
		complete = function(prefix)
			local out = {}
			for _, mode in ipairs({ "fullscreen", "inline" }) do
				if string.find(mode, prefix, 1, true) == 1 then
					out[#out + 1] = { label = mode, insert = mode }
				end
			end
			return out
		end,
		run = function(args)
			return require("commands.tui")(args)
		end,
	})

	reg("effort", {
		description = "Set reasoning effort (/effort [level] [--session]; lists the model's levels)",
		args = "[level]",
		auto_execute = true,
		complete = function(prefix)
			local out = {}
			local m = ctx:get("llm") and ctx:get("llm"):current()
			for _, e in ipairs(require("commands.effort").levels(m, ctx:get("llm")) or {}) do
				if string.find(e, prefix, 1, true) == 1 then
					out[#out + 1] = { label = e, insert = e }
				end
			end
			return out
		end,
		run = function(args)
			return require("commands.reasoning")(ctx, args)
		end,
	})

	reg("fast", {
		description = "Switch the model's Fast speed (/fast [on|off] [--session])",
		args = "[on|off]",
		auto_execute = true,
		run = function(args)
			return require("commands.speed")(ctx, args)
		end,
	})
end

local function register_ops(ctx, commands)
	local function reg(n, d)
		commands:register(n, d)
	end

	reg("doctor", {
		description = "Check the installation, credentials, plugins and MCP servers",
		acp_args = false,
		run = function()
			local _, text = require("commands.doctor")(ctx)
			return text
		end,
	})

	reg("report", {
		args = "[session]",
		auto_execute = true,
		description = "Write a redacted bug report file (/report [session])",
		acp_args = false,
		run = function(args)
			return require("commands.report")(ctx, args)
		end,
	})

	reg("theme", {
		description = "Pick the theme flavor (auto / dark / light / installed flavors)",
		acp_args = false,
		args = "[flavor]",
		auto_execute = true,
		run = function(args)
			return require("commands.theme")(ctx, args)
		end,
	})

	reg("terminal-setup", {
		description = "Check this terminal's keys (Shift+Enter, Alt+Enter) and show how to fix them",
		availability = "tui",
		acp_args = false,
		run = function()
			require("commands.terminal_setup")(ctx)
		end,
	})

	reg("memory", {
		description = "Show the instruction files (AGENTS.md) in effect; /memory add [--user] <text>",
		args = "[add [--user] <text>]",
		auto_execute = true,
		run = function(args)
			return require("commands.memory")(ctx, args)
		end,
	})

	reg("reload", {
		args = "[plugin|config]",
		auto_execute = true,
		availability = "idle",
		description = "Reload plugins (/reload [plugin]) or the configuration (/reload config)",
		run = function(args)
			return require("commands.reload")(ctx, args)
		end,
	})

	ctx:on("reload/completed", function(r)
		local parts = { T("Reloaded {n} plugin(s)", { n = #(r.reloaded or {}) }) }
		if #(r.added or {}) > 0 then
			parts[#parts + 1] = T("started {plugins}", { plugins = table.concat(r.added, ", ") })
		end
		if #(r.removed or {}) > 0 then
			parts[#parts + 1] = T("unloaded {plugins}", { plugins = table.concat(r.removed, ", ") })
		end
		ui.notify(table.concat(parts, " · "), "success")
		for _, n in ipairs(r.notices or {}) do
			ui.notify(n, "warning")
		end
	end)

	reg("hotkeys", {
		description = "Show key bindings",
		availability = "tui",
		acp_args = false,
		run = function()
			return require("commands.hotkeys")(ctx)
		end,
	})

	reg("login", {
		args = "[provider]",
		auto_execute = true,
		description = "Log in to a provider (/login [provider])",
		acp_args = false,
		run = function(args)
			return require("commands.login")(ctx, args)
		end,
	})

	reg("add-dir", {
		acp_args = "<path>",
		args = "[path]",
		auto_execute = true,
		description = "Add a directory to the workspace (/add-dir <path>)",
		run = function(args)
			return require("commands.add_dir")(ctx, args)
		end,
	})

	reg("debug", {
		description = "Show recent log lines and the latest crash report",
		acp_args = false,
		run = function()
			return require("commands.debug")(ctx)
		end,
	})

	reg("logout", {
		args = "[provider]",
		auto_execute = true,
		description = "Remove a provider's stored credentials (/logout [provider])",
		acp_args = "provider",
		complete = function(prefix)
			local out = {}
			for _, n in ipairs(ctx:get("llm"):logged_in()) do
				if n:find(prefix, 1, true) == 1 then
					out[#out + 1] = { label = n, insert = n }
				end
			end
			return out
		end,
		run = function(args)
			return require("commands.logout")(ctx, args)
		end,
	})
end

function M.register(ctx, commands, stacks, registry, run_local)
	register_core(ctx, commands, stacks, registry)
	register_browse_and_reasoning(ctx, commands, registry, run_local)
	register_ops(ctx, commands)
end

return M
