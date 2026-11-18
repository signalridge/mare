-- shell-mode: `!cmd` runs a shell command and puts command + output into the context (the model
-- sees it on the next turn); `!!cmd` runs it without adding anything to the context.
-- Uses the same shell, prelude and MARE_* environment as the bash tool.

return {
	name = "shell-mode",
	cordis = true,
	inject = { "tools", "task" },
	config_schema = {
		timeout_ms = { type = "integer", default = 600000, desc = "Timeout of a `!cmd` command." },
		-- what the model sees of the output (middle-truncated beyond this)
		context_max_lines = {
			type = "integer",
			default = 2000,
			desc = "Lines of output the model sees (middle-truncated beyond this).",
		},
		context_max_bytes = {
			type = "integer",
			default = 50 * 1024,
			desc = "Bytes of output the model sees (middle-truncated beyond this).",
		},
		-- collapsed transcript preview; the expanded view (Ctrl+O) always shows everything
		preview_lines = {
			type = "integer",
			default = 5,
			desc = "Lines of the collapsed transcript preview; Ctrl+O always shows everything.",
		},
	},
	apply = function(ctx, cfg)
		-- the optional agent service, read on each call (ck2-interface §14.4)
		local agent_svc = require("mare_lib").follow(ctx, "agent")
		local U = mare.ui

		-- `!` / `!!` on an empty input enter shell mode only while this plugin says so; the look
		-- is ours too (the core just draws it)
		U.editor_config({
			shell = {
				placeholder = "Shell command… (esc to leave shell mode)",
				private_placeholder = "Shell command, output kept out of the context… (esc to leave)",
				border = "MareAccent",
			},
		})
		ctx:effect(function()
			return function()
				U.editor_config({ shell = false })
			end
		end, "shell-mode editor")

		-- the running `!cmd`s: Esc / Ctrl+C abort them (SPEC §6.8.1 row 8: pi abortBash) — SIGINT to
		-- the process group, then SIGTERM, then SIGKILL; a second Ctrl+C forces the kill
		local running = {}
		-- when the last command ended: the interrupt that stopped it can reach this handler after
		-- the process is already gone (another path signalled it first), and must still be consumed
		local last_end = -math.huge
		local submit
		-- steps of ui's ordered interrupt and submit chains (handoff cke-interface "Ordered
		-- chains"), registered while the ui service is up
		ctx:inject({ "ui" }, function(sub)
			sub.ui:handler("interrupt", "shell-mode", { order = 10 }, function()
				local any = mare.task.clock() - last_end < 500
				for tok in pairs(running) do
					tok:cancel()
					any = true
				end
				-- taken: not an agent interrupt too
				return any
			end)
			sub.ui:handler("submit", "shell-mode", { order = 30 }, function(ev)
				return submit(ev)
			end)
		end)

		submit = function(ev)
			local text = ev.text or ""
			local private, cmd = false, string.match(text, "^!!%s*(.+)$")
			if cmd then
				private = true
			else
				cmd = string.match(text, "^!%s*(.+)$")
			end
			if not cmd then
				return false
			end
			local tok = mare.task.token()
			running[tok] = true
			ctx:spawn(function()
				local run, show = require("shell-mode.execute")(ctx, cfg, running, function()
					last_end = mare.task.clock()
				end)
				if U.connected() then
					U.working("Running " .. mare.text.trunc_width(cmd, 40))
				end
				local out, code = run(cmd, tok)
				if U.connected() then
					U.working(nil)
				end
				show(cmd, out, code, private)
				local agent = agent_svc()
				if private or not agent then
					return
				end
				local body = mare.text.truncate(
					out,
					{ max_lines = cfg.context_max_lines, max_bytes = cfg.context_max_bytes, keep = "middle" }
				)
				local xml = ('<bash command="%s" exit_code="%d">\n%s\n</bash>'):format(
					(string.gsub(cmd, '"', "&quot;")),
					code,
					body
				)
				if agent:busy() then
					-- mid-run: deliver after the current tool results, like a steer message
					agent:steer(xml)
				else
					agent:append({ role = "user", shell = true, content = { { type = "text", text = xml } } })
				end
			end)
			return true
		end
	end,
}
